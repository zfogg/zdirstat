#[cfg(test)]
use crate::scan::{
    preview::{IncrementalSnapshotSource, ProgressiveSnapshot},
    progressive::{LoadingEvent, LoadingScan},
};
use crate::{
    loading::{LoadingKind, LoadingProgress, LoadingSource, LoadingTracker},
    scan::ScanEvent,
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, Snapshot,
        SnapshotTimes,
    },
};
use std::{
    io,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::watch;

#[cfg(test)]
const PREVIEW_LIMIT: usize = 100_000;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(super) struct LocalScanView {
    pub snapshot: Option<Arc<Snapshot>>,
    pub paged_ready: Option<PagedLocalReady>,
    pub authority: Option<LocalScanAuthority>,
    pub progress: LoadingProgress,
    pub active: bool,
    pub following: bool,
    pub problem: Option<String>,
    pub fallback_reason: Option<&'static str>,
    pub provider: Option<&'static str>,
}

#[derive(Clone)]
pub(super) struct LocalScanAuthority {
    pub root: crate::cleanup::NativeCleanupRoot,
    pub ntfs_mft: bool,
}

#[derive(Clone)]
pub(super) struct PagedLocalReady {
    pub database: PathBuf,
    pub root: PathBuf,
    pub revision: crate::index::Revision,
    pub preview: Option<Arc<crate::index::preview::PreviewDirectory>>,
    pub database_owner: Option<Arc<dyn Send + Sync>>,
}

struct TemporaryIndexDirectory {
    directory: tempfile::TempDir,
    _registration: crate::scan::internal_paths::InternalDirectory,
}

impl TemporaryIndexDirectory {
    fn new() -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("zdirstat-scan-")
            .tempdir()?;
        let registration =
            crate::scan::internal_paths::InternalDirectory::register(directory.path())?;
        Ok(Self {
            directory,
            _registration: registration,
        })
    }
}

enum FinishedLocalRefresh {
    Snapshot(Snapshot),
    Paged(PagedLocalReady),
    Incomplete,
}

fn finish_local_refresh(
    index: &crate::index::Index,
    database: &std::path::Path,
    root: &std::path::Path,
    snapshot_limit: u32,
) -> Result<FinishedLocalRefresh, Box<dyn std::error::Error + Send + Sync>> {
    let read = index.read()?;
    let mut after = None;
    let mut count = 0_u64;
    loop {
        let page = read.entries_after(root, after, 512)?;
        if page.is_empty() {
            break;
        }
        if page.iter().any(|entry| entry.entry.stale) {
            return Ok(FinishedLocalRefresh::Incomplete);
        }
        count = count
            .checked_add(page.len() as u64)
            .ok_or("too many index entries")?;
        after = page.last().map(|entry| entry.entry.id);
    }
    if count == 0 {
        return Err("refresh produced no committed snapshot".into());
    }
    if count <= u64::from(snapshot_limit) {
        return Ok(FinishedLocalRefresh::Snapshot(
            read.snapshot(root)?
                .ok_or("refresh produced no committed snapshot")?,
        ));
    }
    Ok(FinishedLocalRefresh::Paged(PagedLocalReady {
        database: database.to_owned(),
        root: root.to_owned(),
        revision: read.watermark(),
        preview: None,
        database_owner: None,
    }))
}

impl LocalScanView {
    fn fail_generation(&mut self, initial: Option<Arc<Snapshot>>, message: String) {
        self.snapshot = initial;
        self.paged_ready = None;
        self.problem = Some(message);
    }
}

pub(super) struct LocalScanFeed {
    pub view: watch::Receiver<LocalScanView>,
    stop: Arc<AtomicBool>,
}

impl LocalScanFeed {
    #[cfg(test)]
    pub fn fixture(initial: LocalScanView) -> (Self, watch::Sender<LocalScanView>) {
        let (sender, view) = watch::channel(initial);
        (
            Self {
                view,
                stop: Arc::new(AtomicBool::new(false)),
            },
            sender,
        )
    }
    /// Consume the last value even when the producer has already exited.
    pub fn poll(&mut self) -> (Option<LocalScanView>, bool) {
        let changed = self.view.has_changed();
        let closed = changed.is_err();
        let latest = changed
            .as_ref()
            .copied()
            .unwrap_or(true)
            .then(|| self.view.borrow_and_update().clone());
        (latest, closed)
    }

    /// Show only the observations from one admitted remote refresh.
    pub fn start_remote_refresh(client: crate::api::Client, root: PathBuf) -> io::Result<Self> {
        let placeholder = Self::placeholder(&root)?;
        let initial = LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::RemoteIndex,
                completed: 0,
                total: None,
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        thread::Builder::new().name("zdirstat-remote-refresh".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    updates.send_modify(|state| { state.active = false; state.problem = Some(error.to_string()); });
                    return;
                }
            };
            let result = runtime.block_on(async {
                tokio::select! {
                    result = crate::api::stream_forced_refresh(&client, &root, |update| {
                        updates.send_modify(|state| match update {
                            crate::api::ForcedRefreshUpdate::Preview(snapshot) => {
                                let files = snapshot.entries().filter(|entry| entry.kind == EntryKind::File).count();
                                state.progress.completed = files as u64;
                                state.snapshot = Some(Arc::new(snapshot));
                                state.problem = None;
                            }
                            crate::api::ForcedRefreshUpdate::Clear => {
                                state.snapshot = Some(placeholder.clone());
                                state.progress.completed = 0;
                            }
                            crate::api::ForcedRefreshUpdate::Problem(problem) => state.problem = Some(problem),
                        });
                    }) => Some(result),
                    _ = async {
                        while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; }
                    } => None,
                }
            });
            if let Some(result) = result {
                updates.send_modify(|state| {
                    state.active = false;
                    match result {
                        Ok(snapshot) if !snapshot.entries().any(|entry| entry.stale) => {
                            state.snapshot = Some(Arc::new(snapshot));
                            state.problem = None;
                        }
                        Ok(_) => {
                            state.snapshot = Some(placeholder.clone());
                            state.problem = Some("refresh retained stale entries; a refreshed-only view is unavailable".into());
                        }
                        Err(error) => {
                            state.snapshot = Some(placeholder.clone());
                            state.problem = Some(error);
                        }
                    }
                });
            }
        })?;
        Ok(Self { view, stop })
    }

    pub fn placeholder(root: &std::path::Path) -> io::Result<Arc<Snapshot>> {
        let started = SystemTime::now();
        let placeholder = Snapshot::new(
            EntryId(1),
            [Entry {
                id: EntryId(1),
                parent: None,
                path: root.to_path_buf(),
                kind: EntryKind::Directory,
                object: None,
                observed_bytes: ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                },
                subtree_bytes: ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                },
                descendants: Counts::default(),
                observed_at: None,
                modified_at: None,
                created_at: None,
                coverage: Coverage::Unobserved,
                stale: false,
            }],
            SnapshotTimes {
                started_at: started,
                finished_at: started,
                reference_at: started,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .map_err(io::Error::other)?;
        Ok(Arc::new(placeholder))
    }

    #[cfg(test)]
    pub fn start(root: PathBuf, ntfs_mft: bool) -> io::Result<Self> {
        let initial = LocalScanView {
            snapshot: None,
            paged_ready: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::Files,
                completed: 0,
                total: Some(0),
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        thread::Builder::new()
            .name("zdirstat-local-scan".into())
            .spawn(move || {
                let mut state = updates.borrow().clone();
                let initial = Self::placeholder(&root).ok();
                let scan = LoadingScan::start(root, ntfs_mft, 4096);
                let mut preview = Some(ProgressiveSnapshot::new(PREVIEW_LIMIT));
                let mut next = Instant::now();
                let mut generation = 0;
                let mut found = 0u64;
                let mut sized = 0u64;
                let mut denied = None;
                loop {
                    if cancelled.load(Ordering::Acquire) {
                        scan.cancel();
                        return;
                    }
                    let event = match scan.try_recv() {
                        Ok(event) => event,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            state.active = false;
                            state.problem = Some("scan worker stopped before completion".into());
                            updates.send_replace(state);
                            return;
                        }
                    };
                    let borrowed = match &event {
                        LoadingEvent::Reset {
                            generation: next_generation,
                        } => {
                            generation = *next_generation;
                            state.provider = None;
                            found = 0;
                            sized = 0;
                            preview = Some(ProgressiveSnapshot::new(PREVIEW_LIMIT));
                            state.snapshot = initial.clone();
                            state.problem = None;
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: 0,
                                total: Some(0),
                            };
                            None
                        }
                        LoadingEvent::FallbackReason {
                            generation: current,
                            reason,
                        } if *current == generation => {
                            state.fallback_reason = Some(*reason);
                            None
                        }
                        LoadingEvent::ProviderStarting {
                            generation: current,
                            name,
                        }
                        | LoadingEvent::Provider {
                            generation: current,
                            name,
                        } if *current == generation => {
                            state.provider = Some(*name);
                            None
                        }
                        LoadingEvent::Started { .. } => {
                            state.progress.kind = LoadingKind::Files;
                            None
                        }
                        LoadingEvent::Records {
                            completed, total, ..
                        } => {
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Mft,
                                completed: *completed,
                                total: *total,
                            };
                            None
                        }
                        LoadingEvent::FileFound {
                            generation: current,
                        } if *current == generation => {
                            found += 1;
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: sized,
                                total: Some(found),
                            };
                            None
                        }
                        LoadingEvent::DiscoveryFinished {
                            generation: current,
                        } if *current == generation => {
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: sized,
                                total: Some(found),
                            };
                            None
                        }
                        LoadingEvent::Observation {
                            generation: current,
                            observation,
                        } if *current == generation => {
                            if observation.kind == EntryKind::File {
                                sized += 1;
                            }
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: sized,
                                total: Some(found),
                            };
                            Some(ScanEvent::Observed(observation))
                        }
                        LoadingEvent::Issue {
                            generation: current,
                            issue,
                        } if *current == generation => {
                            if issue.kind == io::ErrorKind::PermissionDenied {
                                denied = Some(format!(
                                    "Permission denied while scanning {:?}: {}",
                                    issue.path, issue.message
                                ));
                                scan.cancel();
                            }
                            Some(ScanEvent::Issue(issue))
                        }
                        LoadingEvent::DirectoryFinished {
                            generation: current,
                            path,
                            coverage,
                        } if *current == generation => Some(ScanEvent::DirectoryFinished {
                            path,
                            coverage: *coverage,
                        }),
                        LoadingEvent::Finished {
                            generation: current,
                            ..
                        } if *current == generation => None,
                        _ => None,
                    };
                    if let Some(event) = borrowed
                        && let Some(builder) = &mut preview
                        && let Err(error) = builder.accept(event)
                    {
                        state.problem = Some(error.to_string());
                        preview = None;
                    }
                    if let LoadingEvent::Finished {
                        generation: current,
                        result,
                    } = event
                        && current == generation
                    {
                        state.active = false;
                        state.progress = LoadingProgress {
                            kind: LoadingKind::Files,
                            completed: sized,
                            total: Some(found.max(sized)),
                        };
                        match (denied, result) {
                            (Some(error), _) => {
                                state.fail_generation(initial.clone(), error);
                            }
                            (None, Ok(snapshot)) => {
                                state.snapshot = Some(Arc::new(snapshot));
                                state.problem = None;
                            }
                            (None, Err(error)) => {
                                state.fail_generation(initial.clone(), error.to_string());
                            }
                        }
                        updates.send_replace(state);
                        return;
                    }
                    if denied.is_some() {
                        state.active = false;
                        state.snapshot = initial.clone();
                        state.problem = denied;
                        updates.send_replace(state);
                        return;
                    }
                    if Instant::now() >= next {
                        if let Some(builder) = &mut preview {
                            match builder.snapshot() {
                                Ok(Some(snapshot)) => state.snapshot = Some(Arc::new(snapshot)),
                                Ok(None) => {}
                                Err(error) => {
                                    state.problem = Some(error.to_string());
                                    preview = None;
                                }
                            }
                        }
                        updates.send_replace(state.clone());
                        next = Instant::now() + PREVIEW_INTERVAL;
                    }
                }
            })?;
        Ok(Self { view, stop })
    }

    /// Refresh a local index while publishing only observations from this scan.
    pub fn start_local_refresh(
        root: PathBuf,
        database: PathBuf,
        ntfs_mft: bool,
    ) -> io::Result<Self> {
        Self::start_local_refresh_interval(root, database, ntfs_mft, PREVIEW_INTERVAL)
    }

    pub fn start_ephemeral(root: PathBuf, ntfs_mft: bool) -> io::Result<Self> {
        let owner = Arc::new(TemporaryIndexDirectory::new()?);
        let database = owner.directory.path().join("index.sqlite");
        Self::start_local_refresh_owned(root, database, ntfs_mft, PREVIEW_INTERVAL, Some(owner))
    }

    fn start_local_refresh_interval(
        root: PathBuf,
        database: PathBuf,
        ntfs_mft: bool,
        preview_interval: Duration,
    ) -> io::Result<Self> {
        Self::start_local_refresh_owned(root, database, ntfs_mft, preview_interval, None)
    }

    fn start_local_refresh_owned(
        root: PathBuf,
        database: PathBuf,
        ntfs_mft: bool,
        preview_interval: Duration,
        database_owner: Option<Arc<dyn Send + Sync>>,
    ) -> io::Result<Self> {
        let placeholder = Self::placeholder(&root)?;
        let initial = LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::Files,
                completed: 0,
                total: Some(0),
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        thread::Builder::new()
            .name("zdirstat-local-index-refresh".into())
            .spawn(move || {
                let mut state = updates.borrow().clone();
                state.authority = crate::cleanup::NativeCleanupRoot::capture(&root)
                    .ok()
                    .map(|root| LocalScanAuthority { root, ntfs_mft });
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let result = (|| -> Result<FinishedLocalRefresh, Box<dyn std::error::Error + Send + Sync>> {
                    let parent = database
                        .parent()
                        .filter(|path| !path.as_os_str().is_empty())
                        .unwrap_or(std::path::Path::new("."));
                    let (_lease, database) =
                        crate::api::WriterLease::acquire_for_index(parent, &database)?;
                    let index = crate::index::Index::open(&database)?;
                    let mut builder = crate::index::preview::PreviewIndex::new(root.clone())?;
                    let mut found = 0_u64;
                    let mut sized = 0_u64;
                    let mut denied = None;
                    let mut preview_failure = None;
                    let mut next = Instant::now();
                    let update = index.scan_with_method(&root, ntfs_mft, |event| {
                        if cancelled.load(Ordering::Acquire) {
                            return ControlFlow::Break(());
                        }
                        match &event {
                            ScanEvent::MftProgress {
                                processed, total, ..
                            } => {
                                state.progress = LoadingProgress {
                                    kind: LoadingKind::Mft,
                                    completed: *processed,
                                    total: Some(*total),
                                };
                            }
                            ScanEvent::Started(_) => state.progress.kind = LoadingKind::Files,
                            ScanEvent::FileFound => {
                                found += 1;
                                state.progress = LoadingProgress {
                                    kind: LoadingKind::Files,
                                    completed: sized,
                                    total: Some(found),
                                };
                            }
                            ScanEvent::Observed(observation)
                                if observation.kind == EntryKind::File =>
                            {
                                sized += 1;
                                state.progress = LoadingProgress {
                                    kind: LoadingKind::Files,
                                    completed: sized,
                                    total: Some(found.max(sized)),
                                };
                            }
                            ScanEvent::Fallback => {
                                state.provider = None;
                                found = 0;
                                sized = 0;
                                match crate::index::preview::PreviewIndex::new(root.clone()) {
                                    Ok(next) => builder = next,
                                    Err(error) => {
                                        preview_failure = Some(error.to_string());
                                        return ControlFlow::Break(());
                                    }
                                }
                                state.snapshot = Some(placeholder.clone());
                                state.paged_ready = None;
                                state.progress = LoadingProgress {
                                    kind: LoadingKind::Files,
                                    completed: 0,
                                    total: Some(0),
                                };
                                state.problem = None;
                                updates.send_replace(state.clone());
                            }
                            ScanEvent::FallbackReason(reason) => {
                                state.fallback_reason = Some(*reason);
                                updates.send_replace(state.clone());
                            }
                            ScanEvent::ProviderStarting(provider) | ScanEvent::Provider(provider) => {
                                state.provider = Some(*provider);
                                updates.send_replace(state.clone());
                            }
                            ScanEvent::Issue(issue)
                                if issue.kind == io::ErrorKind::PermissionDenied =>
                            {
                                denied = Some(format!(
                                    "Permission denied while scanning {:?}: {}",
                                    issue.path, issue.message
                                ));
                                return ControlFlow::Break(());
                            }
                            _ => {}
                        }
                        if !matches!(event, ScanEvent::Fallback)
                            && let Err(error) = builder.accept(event)
                        {
                            preview_failure = Some(error.to_string());
                            return ControlFlow::Break(());
                        }
                        if Instant::now() >= next
                            || (state.paged_ready.is_none()
                                && matches!(event, ScanEvent::Observed(observation) if observation.path == root))
                        {
                            if let Err(error) = builder.flush() {
                                preview_failure = Some(error.to_string());
                                return ControlFlow::Break(());
                            }
                            let starting_preview = builder.revision().0 > 0 && state.paged_ready.is_none();
                            if starting_preview {
                                state.snapshot = None;
                                state.paged_ready = Some(PagedLocalReady {
                                    database: builder.database(),
                                    root: root.clone(),
                                    revision: builder.revision(),
                                    preview: Some(builder.owner()),
                                    database_owner: None,
                                });
                            }
                            updates.send_replace(state.clone());
                            if starting_preview {
                                let preview = builder.owner();
                                while !preview.installed() {
                                    if cancelled.load(Ordering::Acquire) {
                                        return ControlFlow::Break(());
                                    }
                                    thread::sleep(Duration::from_millis(10));
                                }
                            }
                            next = Instant::now() + preview_interval;
                        }
                        ControlFlow::Continue(())
                    });
                    if let Some(error) = denied {
                        return Err(error.into());
                    }
                    if let Some(error) = preview_failure {
                        return Err(error.into());
                    }
                    let update = update?;
                    if cancelled.load(Ordering::Acquire) {
                        return Err("refresh cancelled".into());
                    }
                    index.commit_revision(&[update])?;
                    let snapshot_limit = if state.paged_ready.is_some() { 0 } else { crate::index::MAX_SNAPSHOT_ENTRIES };
                    let finished = finish_local_refresh(&index, &database, &root, snapshot_limit)?;
                    if matches!(finished, FinishedLocalRefresh::Incomplete) {
                        builder.flush()?;
                    }
                    Ok(finished)
                })();
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                state.active = false;
                let should_follow = matches!(&result, Ok(FinishedLocalRefresh::Snapshot(_)));
                state.following = should_follow;
                match result {
                    Ok(FinishedLocalRefresh::Snapshot(snapshot)) => {
                        state.snapshot = Some(Arc::new(snapshot));
                        state.problem = None;
                        state.progress.total = Some(state.progress.completed);
                    }
                    Ok(FinishedLocalRefresh::Paged(mut ready)) => {
                        ready.database_owner = database_owner;
                        state.paged_ready = Some(ready);
                        state.problem = None;
                        state.progress.total = Some(state.progress.completed);
                    }
                    Ok(FinishedLocalRefresh::Incomplete) => {
                        state.problem = Some("Refresh is incomplete; showing only newly observed entries".into());
                    }
                    Err(error) => {
                        state.fail_generation(Some(placeholder), error.to_string());
                    }
                }
                updates.send_replace(state.clone());
                if should_follow {
                    match Self::start_index(root, database) {
                        Ok(mut follower) => {
                            while !cancelled.load(Ordering::Acquire) {
                                let (latest, closed) = follower.poll();
                                if let Some(mut latest) = latest {
                                    latest.fallback_reason = state.fallback_reason;
                                    latest.provider = state.provider;
                                    updates.send_replace(latest);
                                }
                                if closed {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                        }
                        Err(error) => {
                            state.following = false;
                            state.problem = Some(error.to_string());
                            updates.send_replace(state);
                        }
                    }
                }
            })?;
        Ok(Self { view, stop })
    }

    /// Load and follow a locally readable committed index without the API.
    pub fn start_index(root: PathBuf, database: PathBuf) -> io::Result<Self> {
        use crate::loading::SnapshotSource;
        let tracker = Arc::new(LoadingTracker::new(LoadingKind::LocalIndex));
        let initial = LocalScanView {
            snapshot: None,
            paged_ready: None,
            authority: None,
            progress: tracker.progress(),
            active: true,
            following: true,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let sampler_stop = stop.clone();
        let sampler_tracker = tracker.clone();
        let sampler_updates = updates.clone();
        thread::Builder::new()
            .name("zdirstat-index-progress".into())
            .spawn(move || {
                while !sampler_stop.load(Ordering::Acquire) {
                    thread::sleep(PREVIEW_INTERVAL);
                    sampler_updates.send_if_modified(|state| {
                        if !state.active {
                            return false;
                        }
                        state.progress = sampler_tracker.progress();
                        true
                    });
                }
            })?;
        thread::Builder::new()
            .name("zdirstat-local-index".into())
            .spawn(move || {
                let mut last = None;
                while !cancelled.load(Ordering::Acquire) {
                    let revision =
                        crate::index::Index::read_existing(&database).map(|read| read.watermark());
                    match revision {
                        Ok(revision) if last != Some(revision) => {
                            tracker.reset();
                            updates.send_modify(|state| {
                                state.active = true;
                                state.problem = None;
                            });
                            let mut source = crate::index::source::LocalIndexSource {
                                database: database.clone(),
                                requested: root.clone(),
                            };
                            let result =
                                source.load(tracker.as_ref(), &mut |_| ControlFlow::Continue(()));
                            updates.send_modify(|state| {
                                state.active = false;
                                state.progress = tracker.progress();
                                match result {
                                    Ok(snapshot) => {
                                        state.snapshot = Some(Arc::new(snapshot));
                                        state.problem = None;
                                    }
                                    Err(error) => state.problem = Some(error.to_string()),
                                }
                            });
                            last = Some(revision);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            updates.send_modify(|state| {
                                state.active = false;
                                state.problem = Some(error.to_string());
                            });
                        }
                    }
                    thread::sleep(PREVIEW_INTERVAL);
                }
            })?;
        Ok(Self { view, stop })
    }
}
impl Drop for LocalScanFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_generation_discards_provisional_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let initial = LocalScanFeed::placeholder(root.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let provisional = LocalScanFeed::placeholder(other.path()).unwrap();
        let disk_preview =
            crate::index::preview::PreviewIndex::new(other.path().to_owned()).unwrap();
        let mut view = LocalScanView {
            snapshot: Some(provisional),
            paged_ready: Some(PagedLocalReady {
                database: disk_preview.database(),
                root: other.path().to_owned(),
                revision: crate::index::Revision(1),
                preview: Some(disk_preview.owner()),
                database_owner: None,
            }),
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::Files,
                completed: 1,
                total: Some(1),
            },
            active: false,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        view.fail_generation(Some(initial.clone()), "scan failed".into());
        assert!(Arc::ptr_eq(view.snapshot.as_ref().unwrap(), &initial));
        assert!(view.paged_ready.is_none());
        assert_eq!(view.problem.as_deref(), Some("scan failed"));
    }

    #[test]
    fn closed_feed_delivers_its_final_value() {
        let tracker = LoadingTracker::new(LoadingKind::Files);
        let initial = LocalScanView {
            snapshot: None,
            paged_ready: None,
            authority: None,
            progress: tracker.progress(),
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (sender, view) = watch::channel(initial.clone());
        let mut feed = LocalScanFeed {
            view,
            stop: Arc::new(AtomicBool::new(false)),
        };
        let mut finished = initial;
        finished.active = false;
        sender.send_replace(finished);
        drop(sender);
        let (latest, closed) = feed.poll();
        assert!(closed);
        assert!(!latest.unwrap().active);
    }

    #[test]
    fn filesystem_feed_finishes_with_discovered_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one"), b"one").unwrap();
        std::fs::write(dir.path().join("two"), b"two").unwrap();
        let feed = LocalScanFeed::start(dir.path().to_path_buf(), false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = feed.view.borrow().clone();
            if !state.active {
                assert!(state.problem.is_none(), "{:?}", state.problem);
                assert_eq!(state.progress.completed, 2);
                assert_eq!(state.progress.total, Some(2));
                assert_eq!(
                    state
                        .snapshot
                        .unwrap()
                        .entries()
                        .filter(|e| e.kind == EntryKind::File)
                        .count(),
                    2
                );
                break;
            }
            assert!(Instant::now() < deadline, "local scan did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    #[test]
    fn mft_fallback_reason_survives_the_local_refresh() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one"), b"one").unwrap();
        let feed = LocalScanFeed::start_ephemeral(dir.path().to_path_buf(), true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let state = feed.view.borrow().clone();
            if let Some(preview) = state
                .paged_ready
                .as_ref()
                .and_then(|ready| ready.preview.as_ref())
            {
                preview.acknowledge();
            }
            if !state.active {
                assert!(state.problem.is_none(), "{:?}", state.problem);
                assert_eq!(
                    state.fallback_reason,
                    Some("root-to-volume identity is unverified")
                );
                assert_eq!(state.provider, Some("walk"));
                break;
            }
            assert!(Instant::now() < deadline, "local refresh did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn local_index_feed_reads_committed_data_without_refreshing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"old").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let database = dir.path().join("index.sqlite3");
        let index = crate::index::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        std::fs::write(root.join("file"), b"new contents").unwrap();
        let feed = LocalScanFeed::start_index(root.clone(), database).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = feed.view.borrow().clone();
            if let Some(snapshot) = state.snapshot {
                let entry = snapshot
                    .entries()
                    .find(|entry| entry.path == root.join("file"))
                    .unwrap();
                assert_eq!(entry.subtree_bytes.apparent, Bytes::Known(3));
                break;
            }
            assert!(state.problem.is_none(), "{:?}", state.problem);
            assert!(Instant::now() < deadline, "local index did not load");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_refresh_shows_only_new_generation_and_clears_on_failure() {
        use crate::{
            api::{Api, Client, ListenerConfig, ReconcileCompletion, Refresh, RefreshReply},
            daemon::Preview,
            index::{Index, Revision},
            snapshot::LocalSnapshotProvider,
        };
        use std::{path::Path, sync::Mutex};

        struct Pending {
            root: PathBuf,
            completion: Mutex<Option<ReconcileCompletion>>,
        }
        impl Refresh for Pending {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Queued
            }
            fn force(&self, _: &Path, completion: ReconcileCompletion) -> Option<u64> {
                *self.completion.lock().unwrap() = Some(completion);
                Some(77)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let base = index.read().unwrap().watermark();
        let old_snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
        assert!(base > Revision(0));
        std::fs::remove_file(root.join("old")).unwrap();
        std::fs::write(root.join("fresh"), b"fresh").unwrap();
        let pending = Arc::new(Pending {
            root: root.clone(),
            completion: Mutex::new(None),
        });
        let api = Api::new(index, pending.clone()).unwrap();
        let listener = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let server = tokio::spawn(listener.serve(std::future::pending()));
        let mut feed = LocalScanFeed::start_remote_refresh(client, root.clone()).unwrap();
        assert!(
            !feed
                .view
                .borrow()
                .snapshot
                .as_ref()
                .unwrap()
                .entries()
                .any(|entry| entry.path.ends_with("old"))
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while pending.completion.lock().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        api.preview(Preview::Snapshot {
            generation: 76,
            base,
            root: root.clone(),
            snapshot: old_snapshot,
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !feed
                .view
                .borrow()
                .snapshot
                .as_ref()
                .unwrap()
                .entries()
                .any(|entry| entry.path.ends_with("old"))
        );
        let fresh = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
        api.preview(Preview::Snapshot {
            generation: 77,
            base,
            root: root.clone(),
            snapshot: fresh,
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow_and_update().clone();
                if state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .entries()
                        .any(|entry| entry.path.ends_with("fresh"))
                }) {
                    assert!(
                        !state
                            .snapshot
                            .unwrap()
                            .entries()
                            .any(|entry| entry.path.ends_with("old"))
                    );
                    break;
                }
                feed.view.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        pending
            .completion
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Err("test failure".into()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow_and_update().clone();
                if !state.active {
                    assert!(state.problem.unwrap().contains("test failure"));
                    assert!(
                        !state
                            .snapshot
                            .unwrap()
                            .entries()
                            .any(|entry| entry.path.ends_with("fresh"))
                    );
                    break;
                }
                if feed.view.changed().await.is_err() {
                    continue;
                }
            }
        })
        .await
        .unwrap();
        drop(feed);
        server.abort();
    }

    #[test]
    fn large_refresh_handoff_is_paged_and_rejects_stale_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = crate::index::Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let FinishedLocalRefresh::Paged(ready) =
            finish_local_refresh(&index, &database, &root, 1).unwrap()
        else {
            panic!("the bounded handoff should use pages");
        };
        assert_eq!(ready.revision, revision);
        let update = crate::index::Update::changes(
            root.clone(),
            revision,
            vec![crate::index::Change::MarkStale {
                path: root.join("file"),
                at: SystemTime::now(),
            }],
        );
        index.commit_revision(&[update]).unwrap();
        assert!(matches!(
            finish_local_refresh(&index, &database, &root, 1).unwrap(),
            FinishedLocalRefresh::Incomplete
        ));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "extensive"]
    fn large_ntfs_local_refresh_finishes_with_paged_index() {
        let root = std::fs::canonicalize(PathBuf::from(
            std::env::var_os("ZDIRSTAT_NTFS_LARGE_MOUNT").expect("large NTFS test mount"),
        ))
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("index.sqlite");
        let mut feed = LocalScanFeed::start_local_refresh(root.clone(), database, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1200);
        let ready = loop {
            let (latest, closed) = feed.poll();
            if let Some(preview) = latest
                .as_ref()
                .and_then(|state| state.paged_ready.as_ref())
                .and_then(|ready| ready.preview.as_ref())
            {
                preview.acknowledge();
            }
            if let Some(state) = latest
                && !state.active
            {
                assert!(state.problem.is_none(), "{:?}", state.problem);
                break state
                    .paged_ready
                    .expect("large refresh should hand off to pages");
            }
            assert!(!closed, "refresh stopped without a result");
            assert!(
                Instant::now() < deadline,
                "large local refresh did not finish"
            );
            thread::sleep(Duration::from_millis(50));
        };
        drop(feed);
        let local = crate::api::LocalIndex::open(&ready.database).unwrap();
        let selected = local.resolve_directory(&root.join("sample/d100")).unwrap();
        assert_eq!(selected.revision, ready.revision);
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
        assert_eq!(page.children.len(), 256);
        assert!(page.next.is_some());
    }

    #[test]
    fn local_refresh_streams_a_fresh_paged_generation_before_completion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = crate::index::Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        std::fs::remove_file(root.join("old")).unwrap();
        std::fs::write(root.join("fresh"), b"fresh").unwrap();
        let mut feed = LocalScanFeed::start_local_refresh_interval(
            root.clone(),
            database.clone(),
            false,
            Duration::ZERO,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let preview = loop {
            let (latest, closed) = feed.poll();
            if let Some(state) = latest
                && let Some(ready) = state.paged_ready
                && ready.preview.is_some()
            {
                assert!(state.active);
                break ready;
            }
            assert!(
                !closed && Instant::now() < deadline,
                "no live preview was published"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let read = crate::index::Index::read_existing(&preview.database).unwrap();
        assert!(read.by_path(&root, &root.join("old")).unwrap().is_none());
        drop(read);
        preview.preview.as_ref().unwrap().acknowledge();
        let ready = loop {
            let (latest, closed) = feed.poll();
            if let Some(state) = latest
                && !state.active
            {
                assert!(state.problem.is_none(), "{:?}", state.problem);
                break state.paged_ready.expect("completed paged refresh");
            }
            assert!(
                !closed && Instant::now() < deadline,
                "refresh did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(ready.preview.is_none());
        let read = crate::index::Index::read_existing(&ready.database).unwrap();
        assert!(read.by_path(&root, &root.join("old")).unwrap().is_none());
        assert!(read.by_path(&root, &root.join("fresh")).unwrap().is_some());
    }

    #[test]
    fn cancelling_before_preview_install_releases_the_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = temp.path().join("index.sqlite");
        let mut feed = LocalScanFeed::start_local_refresh_interval(
            root,
            database.clone(),
            false,
            Duration::ZERO,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let preview = loop {
            let (latest, closed) = feed.poll();
            if let Some(state) = latest
                && let Some(ready) = state.paged_ready
                && ready.preview.is_some()
            {
                break ready;
            }
            assert!(
                !closed && Instant::now() < deadline,
                "no preview was published"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let directory = preview.database.parent().unwrap().to_owned();
        drop(preview);
        drop(feed);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok((lease, _)) =
                crate::api::WriterLease::acquire_for_index(temp.path(), &database)
            {
                drop(lease);
                if !directory.exists() {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "cancelled scan retained its writer lease or preview directory"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn cancelling_ephemeral_scan_releases_temporary_index() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let owner = Arc::new(TemporaryIndexDirectory::new().unwrap());
        let weak = Arc::downgrade(&owner);
        let directory = owner.directory.path().to_owned();
        let database = directory.join("index.sqlite");
        let mut feed = LocalScanFeed::start_local_refresh_owned(
            root,
            database,
            false,
            Duration::ZERO,
            Some(owner),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (latest, closed) = feed.poll();
            if latest.is_some_and(|state| state.paged_ready.is_some()) {
                break;
            }
            assert!(
                !closed && Instant::now() < deadline,
                "no scan preview was published"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(feed);
        while weak.upgrade().is_some() || directory.exists() {
            assert!(
                Instant::now() < deadline,
                "cancelled scan retained its temporary index"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn ephemeral_scan_keeps_index_until_last_reader_closes() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("fresh"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let feed = LocalScanFeed::start_ephemeral(root.clone(), false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let ready = loop {
            let state = feed.view.borrow().clone();
            if let Some(preview) = state
                .paged_ready
                .as_ref()
                .and_then(|ready| ready.preview.as_ref())
            {
                preview.acknowledge();
            }
            if !state.active {
                assert!(state.problem.is_none(), "{:?}", state.problem);
                break state.paged_ready.expect("completed paged scan");
            }
            assert!(Instant::now() < deadline, "ephemeral scan did not finish");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(ready.preview.is_none());
        let directory = ready.database.parent().unwrap().to_owned();
        let local =
            crate::api::LocalIndex::open_with_owner(&ready.database, ready.database_owner.clone())
                .unwrap();
        let read = local.index().read().unwrap();
        assert!(read.by_path(&root, &root.join("fresh")).unwrap().is_some());
        drop(ready);
        drop(feed);
        drop(local);
        assert!(
            directory.exists(),
            "reader must retain its temporary database"
        );
        drop(read);
        while directory.exists() {
            assert!(
                Instant::now() < deadline,
                "temporary database was not removed"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn local_refresh_never_displays_old_committed_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let database = dir.path().join("index.sqlite3");
        let index = crate::index::Index::open(&database).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();
        drop(index);
        std::fs::remove_file(root.join("old")).unwrap();
        std::fs::write(root.join("fresh"), b"fresh").unwrap();
        let feed =
            LocalScanFeed::start_local_refresh(root.clone(), database.clone(), false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let paged = loop {
            let state = feed.view.borrow().clone();
            if let Some(ready) = &state.paged_ready {
                if let Some(preview) = &ready.preview {
                    preview.acknowledge();
                }
                let read = crate::index::Index::read_existing(&ready.database).unwrap();
                assert!(read.by_path(&root, &root.join("old")).unwrap().is_none());
            }
            if let Some(snapshot) = &state.snapshot {
                assert!(!snapshot.entries().any(|entry| entry.path.ends_with("old")));
            }
            if !state.active {
                assert!(state.problem.is_none(), "{:?}", state.problem);
                if let Some(snapshot) = state.snapshot {
                    assert!(
                        snapshot
                            .entries()
                            .any(|entry| entry.path.ends_with("fresh"))
                    );
                    break false;
                }
                let ready = state.paged_ready.expect("completed paged refresh");
                let read = crate::index::Index::read_existing(&ready.database).unwrap();
                assert!(read.by_path(&root, &root.join("fresh")).unwrap().is_some());
                break true;
            }
            assert!(Instant::now() < deadline, "local refresh did not finish");
            thread::sleep(Duration::from_millis(5));
        };
        let committed = crate::index::Index::read_existing(&database)
            .unwrap()
            .snapshot(&root)
            .unwrap()
            .unwrap();
        assert!(
            committed
                .entries()
                .any(|entry| entry.path.ends_with("fresh"))
        );
        std::fs::write(root.join("later"), b"later").unwrap();
        let (_lease, canonical) =
            crate::api::WriterLease::acquire_for_index(dir.path(), &database).unwrap();
        let index = crate::index::Index::open(canonical).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();
        if paged {
            let local = crate::api::LocalIndex::open(&database).unwrap();
            assert!(
                local
                    .index()
                    .read()
                    .unwrap()
                    .by_path(&root, &root.join("later"))
                    .unwrap()
                    .is_some()
            );
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = feed.view.borrow().clone();
            if state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .entries()
                    .any(|entry| entry.path.ends_with("later"))
            }) {
                assert!(state.following);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "local refresh did not follow the later commit"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn local_refresh_reports_writer_contention_without_old_data() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let database = dir.path().join("index.sqlite3");
        let (_lease, _) =
            crate::api::WriterLease::acquire_for_index(dir.path(), &database).unwrap();
        let feed = LocalScanFeed::start_local_refresh(root, database, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = feed.view.borrow().clone();
            if !state.active {
                assert!(state.problem.unwrap().contains("another zdirstat writer"));
                assert_eq!(state.snapshot.unwrap().entries().len(), 1);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "writer contention was not reported"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}
