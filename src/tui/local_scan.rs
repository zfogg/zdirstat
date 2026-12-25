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
    collections::VecDeque,
    io,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::watch;

#[cfg(test)]
const PREVIEW_LIMIT: usize = 100_000;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(500);

/// Retain ordered follow batches until the next preview publication. A slow
/// consumer must restart instead of dropping updates or growing without bound.
#[derive(Debug, Default)]
struct PendingDirectFollow {
    batches: VecDeque<(
        Vec<crate::index::IndexedEntry>,
        Vec<crate::api::direct_mft::DirectoryProgress>,
    )>,
    entries: usize,
    directories: usize,
    bytes: usize,
}

impl PendingDirectFollow {
    fn push(
        &mut self,
        entries: Vec<crate::index::IndexedEntry>,
        directories: Vec<crate::api::direct_mft::DirectoryProgress>,
    ) -> Result<(), crate::api::Error> {
        use crate::api::direct_live::{
            MAX_BATCH_BYTES, MAX_BATCH_ITEMS, MAX_DIRECTORY_UPDATES, encoded_entry_bytes,
        };
        let size =
            encoded_entry_bytes(&entries).map_err(|_| crate::api::Error::DirectResnapshot)?;
        let count = self
            .entries
            .checked_add(entries.len())
            .ok_or(crate::api::Error::DirectResnapshot)?;
        let directory_count = self
            .directories
            .checked_add(directories.len())
            .ok_or(crate::api::Error::DirectResnapshot)?;
        let bytes = self
            .bytes
            .checked_add(size)
            .ok_or(crate::api::Error::DirectResnapshot)?;
        if count > MAX_BATCH_ITEMS
            || directory_count > MAX_DIRECTORY_UPDATES
            || bytes > MAX_BATCH_BYTES
            || (entries.is_empty() && directories.is_empty())
        {
            return Err(crate::api::Error::DirectResnapshot);
        }
        self.entries = count;
        self.directories = directory_count;
        self.bytes = bytes;
        self.batches.push_back((entries, directories));
        Ok(())
    }

    fn apply(
        &mut self,
        preview: &mut crate::api::direct_preview::DirectPreview,
    ) -> io::Result<bool> {
        let batches = std::mem::take(self);
        if batches.batches.is_empty() {
            return Ok(false);
        }
        for (entries, directories) in batches.batches {
            preview.ingest(&entries, &directories)?;
        }
        Ok(true)
    }
}

#[derive(Debug)]
enum DirectFeedError {
    Retry(String),
    Fatal(String),
    Walk { root: PathBuf, scope: PathBuf },
    PageExisting(Box<Entry>),
}

fn direct_view_limit(error: &crate::api::Error) -> bool {
    matches!(error, crate::api::Error::Protocol(message) if message == "direct MFT view entry limit exceeded" || message == "direct MFT view path limit exceeded")
}

/// Stage a read-only direct traversal into a private paged preview. The
/// upstream identities fence observations; the preview has its own local IDs.
#[derive(Default)]
struct ExistingDirectPreview {
    state: Mutex<ExistingDirectPreviewState>,
    invalid: AtomicBool,
}

#[derive(Default)]
struct ExistingDirectPreviewState {
    epoch: u64,
    handle: Option<crate::api::DirectDirectoryHandle>,
    preview: Option<crate::api::direct_preview::DirectPreview>,
    pinned: Option<Arc<crate::index::preview::PreviewHandle>>,
}

impl ExistingDirectPreview {
    fn epoch(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .epoch
    }

    fn publish(
        &self,
    ) -> Result<
        Option<(
            u64,
            crate::api::DirectDirectoryHandle,
            crate::index::preview::PreviewHandle,
        )>,
        crate::api::Error,
    > {
        let mut state = self
            .state
            .lock()
            .map_err(|_| crate::api::Error::DirectResnapshot)?;
        let Some(handle) = state.handle.clone() else {
            return Ok(None);
        };
        let epoch = state.epoch;
        if let Some(pinned) = &state.pinned {
            return Ok(Some((epoch, handle, (**pinned).clone())));
        }
        let preview = state
            .preview
            .as_mut()
            .ok_or(crate::api::Error::DirectResnapshot)?;
        let Some(pinned) = preview
            .pinned()
            .map_err(|error| crate::api::Error::Protocol(format!("direct MFT preview: {error}")))?
        else {
            return Ok(None);
        };
        state.pinned = Some(Arc::new(pinned.clone()));
        Ok(Some((epoch, handle, pinned)))
    }

    /// Apply only changes below the staged scope, preserving their wire order.
    /// A changed or missing identity invalidates the entire preview.
    fn follow(&self, pending: &mut PendingDirectFollow) -> Result<bool, crate::api::Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| crate::api::Error::DirectResnapshot)?;
        let scope = state
            .handle
            .as_ref()
            .ok_or(crate::api::Error::DirectResnapshot)?
            .path
            .clone();
        // Release the cached read transaction before staging writes.
        state.pinned = None;
        let preview = state
            .preview
            .as_mut()
            .ok_or(crate::api::Error::DirectResnapshot)?;
        let mut changed = false;
        let mut summaries = std::collections::BTreeMap::new();
        for (mut entries, directories) in std::mem::take(pending).batches {
            for directory in directories {
                summaries.insert(directory.id, directory);
            }
            entries
                .retain(|entry| entry.entry.path != scope && entry.entry.path.starts_with(&scope));
            if entries.is_empty() {
                continue;
            }
            preview
                .ingest(&entries, &[])
                .map_err(|error| match error.kind() {
                    io::ErrorKind::StorageFull
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::OutOfMemory => {
                        crate::api::Error::Protocol(format!("direct MFT preview: {error}"))
                    }
                    _ => crate::api::Error::DirectResnapshot,
                })?;
            changed = true;
        }
        if !summaries.is_empty() {
            let summaries = summaries.into_values().collect::<Vec<_>>();
            if !preview
                .matches_directory_progress(&summaries)
                .map_err(|error| {
                    crate::api::Error::Protocol(format!("direct MFT preview: {error}"))
                })?
            {
                return Err(crate::api::Error::DirectResnapshot);
            }
        }
        Ok(changed)
    }
}

impl crate::api::direct_snapshot::DirectReadObserver for ExistingDirectPreview {
    fn begin(&self, handle: &crate::api::DirectDirectoryHandle) -> Result<(), crate::api::Error> {
        let preview = crate::api::direct_preview::DirectPreview::new_at(
            handle.path.clone(),
            handle.path.clone(),
            handle.id,
        )
        .map_err(|error| crate::api::Error::Protocol(format!("direct MFT preview: {error}")))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| crate::api::Error::DirectResnapshot)?;
        state.epoch = state.epoch.saturating_add(1);
        state.handle = Some(handle.clone());
        state.pinned = None;
        state.preview = Some(preview);
        self.invalid.store(false, Ordering::Release);
        Ok(())
    }

    fn page(&self, entries: &[crate::index::IndexedEntry]) -> Result<(), crate::api::Error> {
        use crate::api::direct_live::{MAX_BATCH_BYTES, encoded_entry_bytes};
        let mut state = self
            .state
            .lock()
            .map_err(|_| crate::api::Error::DirectResnapshot)?;
        if !entries.is_empty() {
            state.pinned = None;
        }
        let preview = state
            .preview
            .as_mut()
            .ok_or(crate::api::Error::DirectResnapshot)?;
        let mut start = 0;
        let mut bytes = 0usize;
        for (index, entry) in entries.iter().enumerate() {
            let size = encoded_entry_bytes(std::slice::from_ref(entry)).map_err(|error| {
                crate::api::Error::Protocol(format!("direct MFT preview: {error}"))
            })?;
            if size > MAX_BATCH_BYTES.saturating_sub(bytes) {
                preview
                    .ingest(&entries[start..index], &[])
                    .map_err(|error| {
                        crate::api::Error::Protocol(format!("direct MFT preview: {error}"))
                    })?;
                start = index;
                bytes = 0;
            }
            bytes += size;
        }
        if start < entries.len() {
            preview.ingest(&entries[start..], &[]).map_err(|error| {
                crate::api::Error::Protocol(format!("direct MFT preview: {error}"))
            })?;
        }
        Ok(())
    }

    fn invalidate(&self) {
        self.invalid.store(true, Ordering::Release);
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.epoch = state.epoch.saturating_add(1);
        state.handle = None;
        state.pinned = None;
        state.preview = None;
    }
}

/// Do not publish a throttled page after its stream has been invalidated,
/// even if the verification request itself is slow or still in flight.
async fn verify_direct_publication<F>(
    verification: F,
    invalid: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<bool, DirectFeedError>
where
    F: std::future::Future<Output = Result<(), crate::api::Error>>,
{
    let verification = tokio::time::timeout(Duration::from_secs(5), verification);
    tokio::pin!(verification);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Ok(false);
        }
        if invalid.load(Ordering::Acquire) {
            return Err(DirectFeedError::Retry(
                "direct MFT stream invalidated before publication".into(),
            ));
        }
        tokio::select! {
            result = &mut verification => {
                result.map_err(|_| DirectFeedError::Retry("direct MFT verification timed out".into()))?.map_err(direct_feed_error)?;
                if invalid.load(Ordering::Acquire) { return Err(DirectFeedError::Retry("direct MFT stream invalidated before publication".into())); }
                return Ok(!cancelled.load(Ordering::Acquire));
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

fn retained_stale_view(
    current: Option<&Arc<Snapshot>>,
    placeholder: &Arc<Snapshot>,
) -> Arc<Snapshot> {
    let current = current.unwrap_or(placeholder);
    if current.entries().all(|entry| entry.stale) {
        current.clone()
    } else {
        Arc::new(current.stale_copy())
    }
}

struct DirectLiveTask(tokio::task::JoinHandle<()>);
impl Drop for DirectLiveTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct DirectTotalsTask(Option<tokio::task::JoinHandle<Result<(), crate::api::Error>>>);
impl Drop for DirectTotalsTask {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

#[derive(Debug)]
enum ForwardedDirectEvent {
    Batches(PendingDirectFollow),
    Finished,
}

fn flush_direct_live(
    pending: &mut PendingDirectFollow,
    sender: &tokio::sync::mpsc::Sender<Result<ForwardedDirectEvent, crate::api::Error>>,
) -> Result<(), ()> {
    if pending.batches.is_empty() {
        return Ok(());
    }
    sender
        .try_send(Ok(ForwardedDirectEvent::Batches(std::mem::take(pending))))
        .map_err(|_| ())
}

// The subscription validates each wire sequence. Preserve batch order in a
// bounded local envelope, while invalidation bypasses the queue.
async fn forward_direct_live<S>(
    events: S,
    sender: tokio::sync::mpsc::Sender<Result<ForwardedDirectEvent, crate::api::Error>>,
    invalid: Arc<AtomicBool>,
) where
    S: futures_util::Stream<
            Item = Result<crate::api::direct_live::DirectLiveEvent, crate::api::Error>,
        >,
{
    use crate::api::{Error, direct_live::DirectLiveEvent};
    use futures_util::StreamExt;
    futures_util::pin_mut!(events);
    let mut finished = false;
    let mut pending = PendingDirectFollow::default();
    let mut after_finish = PendingDirectFollow::default();
    let mut finish_pending = false;
    let mut disconnected = false;
    let mut received_since_yield = 0;
    let mut tick = tokio::time::interval(PREVIEW_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tokio::select! {
            biased;
            // A continuously ready stream must not starve the publication
            // deadline and overflow the bounded pending batch.
            _ = tick.tick(), if !pending.batches.is_empty() => {
                if flush_direct_live(&mut pending, &sender).is_err() {
                    invalid.store(true, Ordering::Release);
                    return;
                }
                if finish_pending {
                    if sender.try_send(Ok(ForwardedDirectEvent::Finished)).is_err() {
                        invalid.store(true, Ordering::Release);
                        return;
                    }
                    finished = true;
                    finish_pending = false;
                    pending = std::mem::take(&mut after_finish);
                }
                if disconnected && pending.batches.is_empty() {
                    let _ = sender.send(Err(Error::Disconnected)).await;
                    return;
                }
            }
            event = events.next(), if !disconnected => match event {
                Some(Ok(DirectLiveEvent::Batch { entries, directories, .. })) => {
                    let target = if finish_pending { &mut after_finish } else { &mut pending };
                    if target.push(entries, directories).is_err()
                        || pending.entries.saturating_add(after_finish.entries) > crate::api::direct_live::MAX_BATCH_ITEMS
                        || pending.directories.saturating_add(after_finish.directories) > crate::api::direct_live::MAX_DIRECTORY_UPDATES
                        || pending.bytes.saturating_add(after_finish.bytes) > crate::api::direct_live::MAX_BATCH_BYTES
                    {
                        invalid.store(true, Ordering::Release);
                        return;
                    }
                    received_since_yield += 1;
                    if received_since_yield == 64 {
                        received_since_yield = 0;
                        tokio::task::yield_now().await;
                    }
                }
                Some(Ok(DirectLiveEvent::Finished { .. })) => {
                    if finished || finish_pending {
                        invalid.store(true, Ordering::Release);
                        return;
                    }
                    if pending.batches.is_empty() {
                        if sender.try_send(Ok(ForwardedDirectEvent::Finished)).is_err() {
                            invalid.store(true, Ordering::Release);
                            return;
                        }
                        finished = true;
                    } else {
                        finish_pending = true;
                    }
                }
                Some(Err(Error::Disconnected)) if finished || finish_pending => {
                    if pending.batches.is_empty() && !finish_pending {
                        let _ = sender.send(Err(Error::Disconnected)).await;
                        return;
                    }
                    disconnected = true;
                }
                Some(Err(error)) => {
                    invalid.store(true, Ordering::Release);
                    let _ = sender.try_send(Err(error));
                    return;
                }
                Some(Ok(DirectLiveEvent::Invalidated { .. })) => {
                    invalid.store(true, Ordering::Release);
                    let _ = sender.try_send(Err(Error::DirectResnapshot));
                    return;
                }
                None => {
                    invalid.store(true, Ordering::Release);
                    return;
                }
            },
        }
    }
}

/// Continue following the configured walk index when a pending direct source
/// is withdrawn. Never reuse a direct provisional snapshot as committed data.
fn follow_walk_fallback(
    client: &crate::api::Client,
    root: &std::path::Path,
    scope: &std::path::Path,
    placeholder: &Arc<Snapshot>,
    updates: &watch::Sender<LocalScanView>,
    cancelled: &AtomicBool,
) {
    let mut feed = match super::live::LiveFeed::start(
        client.clone(),
        root.to_path_buf(),
        root.to_path_buf(),
        PREVIEW_INTERVAL,
    ) {
        Ok(feed) => feed,
        Err(error) => {
            updates.send_modify(|state| {
                state.snapshot = Some(placeholder.clone());
                state.active = false;
                state.problem = Some(error.to_string());
            });
            return;
        }
    };
    follow_walk_updates(
        client,
        root,
        scope,
        placeholder,
        updates,
        cancelled,
        &mut feed.view,
    );
}

fn follow_walk_updates(
    client: &crate::api::Client,
    root: &std::path::Path,
    scope: &std::path::Path,
    placeholder: &Arc<Snapshot>,
    updates: &watch::Sender<LocalScanView>,
    cancelled: &AtomicBool,
    feed: &mut watch::Receiver<super::live::LiveView>,
) {
    updates.send_modify(|state| {
        state.snapshot = Some(placeholder.clone());
        state.remote_revision = None;
        state.progress = LoadingProgress {
            kind: LoadingKind::RemoteIndex,
            completed: 0,
            total: None,
        };
        state.active = true;
        state.problem = None;
    });
    while !cancelled.load(Ordering::Acquire) {
        match feed.has_changed() {
            Ok(true) => {
                let view = feed.borrow_and_update().clone();
                if view.snapshot_limit {
                    // A full live snapshot is bounded, but the indexed
                    // directory can still be followed through paged reads.
                    // Resolve the exact scope before handing control to the
                    // terminal; an MFT entry ID is not an index entry ID.
                    let result = resolve_walk_handoff(client, root, scope, cancelled);
                    if cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    updates.send_modify(|state| {
                        state.snapshot = Some(placeholder.clone());
                        state.remote_revision = None;
                        state.active = false;
                        match result {
                            Ok(ref initial) => {
                                state.remote_follow = Some(RemoteFollow {
                                    client: Some(client.clone()),
                                    root: initial.source.path.clone(),
                                    directory: Some(initial.directory.id),
                                    live_canonical: None,
                                    direct: None,
                                    refresh_probe: None,
                                    revision: None,
                                    initial: Some(initial.clone()),
                                });
                                state.problem = None;
                            }
                            Err(ref error) => {
                                state.problem =
                                    Some(format!("Could not open the paged walk index: {error}"))
                            }
                        }
                    });
                    return;
                }
                let snapshot = view
                    .preview
                    .as_ref()
                    .map(|(_, snapshot)| snapshot)
                    .or(view.snapshot.as_ref());
                let scoped = snapshot.and_then(|snapshot| {
                    if snapshot.root().path == scope {
                        Some(snapshot.clone())
                    } else {
                        snapshot
                            .entries()
                            .find(|entry| entry.path == scope)
                            .and_then(|entry| snapshot.subtree(entry.id))
                            .map(Arc::new)
                    }
                });
                let progress = view
                    .progress
                    .as_ref()
                    .map(|progress| progress.observed)
                    .unwrap_or(0);
                updates.send_modify(|state| {
                    state.snapshot = Some(scoped.clone().unwrap_or_else(|| placeholder.clone()));
                    // A provisional scan frame is not the committed revision.
                    state.remote_revision = if view.preview.is_none() && scoped.is_some() {
                        view.revision
                    } else {
                        None
                    };
                    state.progress = view
                        .progress
                        .as_ref()
                        .and_then(|progress| progress.loading)
                        .unwrap_or(LoadingProgress {
                            kind: LoadingKind::RemoteIndex,
                            completed: progress,
                            total: None,
                        });
                    state.active = snapshot.is_none()
                        || view.catching_up
                        || view.progress.as_ref().is_some_and(|progress| {
                            matches!(
                                progress.phase,
                                crate::api::RefreshPhase::Queued
                                    | crate::api::RefreshPhase::Scanning
                                    | crate::api::RefreshPhase::Committing
                            )
                        });
                    state.problem = if snapshot.is_some() && scoped.is_none() && !state.active {
                        Some("Requested directory is absent from the indexed root".into())
                    } else {
                        view.refresh_problem.clone().or(view.problem.clone())
                    };
                });
            }
            Ok(false) => {}
            Err(_) => {
                updates.send_modify(|state| {
                    state.active = false;
                    state.problem = Some("Walk index feed stopped unexpectedly".into());
                });
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn resolve_walk_handoff(
    client: &crate::api::Client,
    root: &std::path::Path,
    scope: &std::path::Path,
    cancelled: &AtomicBool,
) -> Result<crate::api::LocalDirectory, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(async {
            let initial = tokio::select! {
                result = client.existing_index_directory(scope, scope, true, true) => {
                    result.map_err(|error| error.to_string())?
                }
                _ = async {
                    while !cancelled.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                } => return Err("loading cancelled".to_owned()),
            }
            .ok_or_else(|| "The requested directory is absent from the walk index".to_owned())?;
            if initial.source.path != root {
                return Err("The indexed root changed during the walk handoff".to_owned());
            }
            Ok(initial)
        })
}

// Direct entry IDs are instance-scoped. Preserve only a displayed directory
// path and resolve it again against the walk index after withdrawal.
fn direct_browse_path(
    snapshot: Option<&Snapshot>,
    selected: Option<EntryId>,
    root: &std::path::Path,
) -> Option<PathBuf> {
    let entry = snapshot?.entry(selected?)?;
    if entry.kind != crate::snapshot::EntryKind::Directory {
        return None;
    }
    crate::query::scope_in_root(&entry.path, root)
}

impl From<String> for DirectFeedError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

impl From<&str> for DirectFeedError {
    fn from(message: &str) -> Self {
        Self::Fatal(message.to_owned())
    }
}

fn direct_feed_error(error: crate::api::Error) -> DirectFeedError {
    let retry = matches!(
        &error,
        crate::api::Error::DirectResnapshot
            | crate::api::Error::DirectUnavailable
            | crate::api::Error::DirectStarting { .. }
            | crate::api::Error::Disconnected
            | crate::api::Error::Timeout
            | crate::api::Error::Transport(_)
            | crate::api::Error::Response {
                status: 409 | 429 | 503,
                ..
            }
    );
    if retry {
        DirectFeedError::Retry(error.to_string())
    } else {
        DirectFeedError::Fatal(error.to_string())
    }
}

fn direct_open_error(error: crate::api::Error, local: bool) -> DirectFeedError {
    if local && matches!(error, crate::api::Error::DirectUnavailable) {
        return local_direct_unavailable();
    }
    direct_feed_error(error)
}

fn local_direct_unavailable() -> DirectFeedError {
    DirectFeedError::Retry(
        "local MFT is unavailable; check raw-volume access or use --server HOST --indexed with an elevated service".into(),
    )
}

fn clear_direct_aggregate(page: &Snapshot) -> Result<Snapshot, DirectFeedError> {
    let entries = page.entries().cloned().map(|mut entry| {
        if entry.kind == EntryKind::Directory {
            entry.descendants = Counts::default();
            entry.subtree_bytes = ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            };
        }
        entry
    });
    Snapshot::new(
        page.root().id,
        entries,
        page.times(),
        page.attribution(),
        page.issues().to_vec(),
    )
    .map_err(|error| DirectFeedError::Fatal(format!("cannot clear invalid MFT totals: {error}")))
}

#[derive(Clone)]
pub(super) struct LocalScanView {
    pub snapshot: Option<Arc<Snapshot>>,
    pub paged_ready: Option<PagedLocalReady>,
    pub remote_revision: Option<crate::index::Revision>,
    pub remote_follow: Option<RemoteFollow>,
    pub authority: Option<LocalScanAuthority>,
    pub progress: LoadingProgress,
    pub active: bool,
    pub following: bool,
    pub problem: Option<String>,
    pub fallback_reason: Option<&'static str>,
    pub provider: Option<&'static str>,
}

fn clear_restarted_partial(
    partial: &super::direct_totals::DirectReadTotals,
    last_epoch: &mut Option<u64>,
    published: bool,
    updates: &watch::Sender<LocalScanView>,
) -> Result<bool, DirectFeedError> {
    let epoch = partial.epoch();
    if last_epoch.is_none_or(|previous| previous == epoch) || !published {
        return Ok(false);
    }
    let page = updates.borrow().snapshot.clone();
    if let Some(page) = page {
        let cleared = clear_direct_aggregate(&page)?;
        updates.send_modify(|state| {
            state.snapshot = Some(Arc::new(cleared));
            state.progress = LoadingProgress {
                kind: LoadingKind::LocalMftDirectory,
                completed: 0,
                total: None,
            };
        });
    }
    *last_epoch = Some(epoch);
    Ok(true)
}

#[derive(Clone)]
pub(super) enum RemoteRefreshProbe {
    Direct,
    Forced,
    Initial,
}

#[derive(Clone)]
pub(super) struct RemoteFollow {
    // Direct-MFT views deliberately do not retain a workspace client. Supply
    // one only when a verified walk-directory handoff is ready.
    pub client: Option<crate::api::Client>,
    pub root: PathBuf,
    pub directory: Option<EntryId>,
    pub live_canonical: Option<PathBuf>,
    pub direct: Option<bool>,
    pub refresh_probe: Option<RemoteRefreshProbe>,
    pub revision: Option<crate::index::Revision>,
    pub initial: Option<crate::api::LocalDirectory>,
}

#[derive(Clone)]
pub(super) struct LocalScanAuthority {
    pub root: crate::cleanup::NativeCleanupRoot,
    pub ntfs_mft: bool,
}

pub(super) struct OpenedLocalIndexData {
    pub local: crate::api::LocalIndex,
    pub initial: crate::api::LocalDirectory,
    pub file_root: Option<PathBuf>,
    pub cleanup_roots: Vec<crate::cleanup::NativeCleanupRoot>,
}
type OpenedLocalIndex = Arc<Mutex<Option<OpenedLocalIndexData>>>;

fn paged_existing_index(
    root: &std::path::Path,
    database: &std::path::Path,
    snapshot_limit: u32,
) -> Result<Option<PagedLocalReady>, crate::index::Error> {
    let local = crate::api::LocalIndex::open(database)?;
    let initial = local.resolve_directory(root)?;
    let counts = initial.directory.descendants;
    let entries = counts
        .files
        .saturating_add(counts.directories)
        .saturating_add(1);
    if entries <= u64::from(snapshot_limit) {
        return Ok(None);
    }
    let revision = initial.revision;
    Ok(Some(PagedLocalReady {
        database: database.to_owned(),
        root: root.to_owned(),
        revision,
        preview: None,
        database_owner: None,
        opened: Some(Arc::new(Mutex::new(Some(OpenedLocalIndexData {
            local,
            initial,
            file_root: None,
            cleanup_roots: Vec::new(),
        })))),
    }))
}

#[derive(Clone)]
pub(super) struct PagedLocalReady {
    pub database: PathBuf,
    pub root: PathBuf,
    pub revision: crate::index::Revision,
    pub preview: Option<Arc<crate::index::preview::PreviewDirectory>>,
    pub database_owner: Option<Arc<dyn Send + Sync>>,
    pub opened: Option<OpenedLocalIndex>,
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

/// A private preview can be reconciled in place only when the scan supplies
/// complete directory evidence. Partial scans keep the separate final index,
/// so provisional rows cannot become retained prior data.
fn reusable_local_stage(
    staged: &crate::scan::StagedScan,
    cancelled: &AtomicBool,
) -> io::Result<bool> {
    if !staged.issues.is_empty() || !staged.failed_paths.is_empty() || staged.root_error.is_some() {
        return Ok(false);
    }
    let mut complete = true;
    staged.stage.visit_nodes_by_path::<io::Error>(|node| {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if node.entry.kind == EntryKind::Directory
            && (node.entry.coverage != Coverage::Complete || node.retain_missing)
        {
            complete = false;
        }
        Ok(())
    })?;
    Ok(complete)
}

pub const PREVIEW_PAGE_LIMIT_MESSAGE: &str = "Scan preview shows only part of the directory";

pub fn provisional_page_snapshot(
    mut page: crate::api::PreviewDirectoryPage,
) -> Result<Snapshot, super::FrameError> {
    let limited = page.page.next.is_some() || page.page.previous.is_some();
    let directory = page.page.directory.entry.path.clone();
    // A page is only a subset of a scan, even when the scan is finishing.
    for entry in page
        .ancestors
        .iter_mut()
        .chain(std::iter::once(&mut page.page.directory))
        .chain(page.page.children.iter_mut())
    {
        if entry.entry.kind == EntryKind::Directory {
            entry.entry.coverage = Coverage::Partial;
        }
    }
    let snapshot = super::paged_live::projection(&page.page, page.ancestors)?;
    Ok(if limited {
        snapshot.with_issue(crate::snapshot::ScanIssue {
            path: directory,
            kind: io::ErrorKind::Other,
            message: PREVIEW_PAGE_LIMIT_MESSAGE.into(),
        })
    } else {
        snapshot
    })
}

fn finish_local_refresh(
    index: &crate::index::Index,
    database: &std::path::Path,
    root: &std::path::Path,
    snapshot_limit: u32,
    cancelled: impl Fn() -> bool,
) -> Result<FinishedLocalRefresh, Box<dyn std::error::Error + Send + Sync>> {
    let check_cancelled = || {
        if cancelled() {
            Err(crate::index::Error::Scan(io::Error::new(
                io::ErrorKind::Interrupted,
                "local index handoff cancelled",
            )))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let read = index.read()?;
    let mut after = None;
    let mut count = 0_u64;
    loop {
        check_cancelled()?;
        let page = read.entries_after(root, after, 512)?;
        check_cancelled()?;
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
            read.snapshot_with(root, |_| check_cancelled())?
                .ok_or("refresh produced no committed snapshot")?,
        ));
    }
    Ok(FinishedLocalRefresh::Paged(PagedLocalReady {
        database: database.to_owned(),
        root: root.to_owned(),
        revision: read.watermark(),
        preview: None,
        database_owner: None,
        opened: None,
    }))
}

impl LocalScanView {
    fn clear_remote_preview(&mut self, placeholder: &Arc<Snapshot>) {
        self.snapshot = Some(placeholder.clone());
        self.progress.kind = LoadingKind::RemoteIndex;
        self.progress.completed = 0;
        self.progress.total = None;
    }

    fn apply_remote_page(
        &mut self,
        placeholder: &Arc<Snapshot>,
        epoch: &mut Option<u64>,
        descriptor: crate::api::PreviewDescriptor,
        page: Option<crate::api::PreviewDirectoryPage>,
        scope: Option<&std::path::Path>,
    ) {
        if *epoch != Some(descriptor.epoch) {
            self.clear_remote_preview(placeholder);
            *epoch = Some(descriptor.epoch);
        }
        if self.progress.kind != LoadingKind::RecheckingFiles {
            self.progress.kind = LoadingKind::Files;
            self.progress.completed = descriptor.files_sized;
            self.progress.total = Some(descriptor.files_found.max(descriptor.files_sized));
        }
        if let Some(page) = page
            && let Ok(snapshot) = provisional_page_snapshot(page)
        {
            let scoped = scope.and_then(|scope| {
                snapshot
                    .entries()
                    .find(|entry| entry.path == scope)
                    .and_then(|entry| snapshot.subtree(entry.id))
            });
            if scope.is_none() || scoped.is_some() {
                self.snapshot = Some(Arc::new(scoped.unwrap_or(snapshot)));
            }
        }
        self.problem = None;
    }

    fn fail_generation(&mut self, initial: Option<Arc<Snapshot>>, message: String) {
        self.snapshot = initial;
        self.paged_ready = None;
        self.problem = Some(message);
    }
}

pub(super) struct LocalScanFeed {
    pub view: watch::Receiver<LocalScanView>,
    stop: Arc<AtomicBool>,
    remote_directory: Option<Arc<Mutex<crate::api::PreviewBrowse>>>,
    remote_page: Option<Arc<Mutex<Option<crate::api::PreviewDirectoryPage>>>>,
    handoff_focus: Option<Arc<Mutex<Option<DirectHandoffFocus>>>>,
}

struct DirectHandoffFocus {
    target: Entry,
    ready: Option<(Arc<Snapshot>, EntryId)>,
}

struct DirectPagingMode {
    page_limit: u32,
    local: bool,
    live: bool,
}

fn same_handoff_directory(before: &Entry, after: &Entry) -> bool {
    before.path == after.path
        && before.object.is_some()
        && before.object == after.object
        && before
            .created_at
            .zip(after.created_at)
            .is_none_or(|(a, b)| a == b)
}

fn same_preview_directory(
    previous: &crate::index::IndexedEntry,
    next: &crate::index::IndexedEntry,
) -> bool {
    let before = &previous.entry;
    let after = &next.entry;
    before.id == after.id
        && before.path == after.path
        && before.kind == after.kind
        && before.object == after.object
        && before.created_at == after.created_at
}

impl LocalScanFeed {
    #[cfg(test)]
    pub fn fixture(initial: LocalScanView) -> (Self, watch::Sender<LocalScanView>) {
        let (sender, view) = watch::channel(initial);
        (
            Self {
                view,
                stop: Arc::new(AtomicBool::new(false)),
                remote_directory: None,
                remote_page: None,
                handoff_focus: None,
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

    pub fn browse_remote_directory(&self, directory: Option<EntryId>) {
        if self
            .handoff_focus
            .as_ref()
            .is_some_and(|focus| focus.lock().map_or(true, |focus| focus.is_some()))
        {
            return;
        }
        if let Some(selected) = &self.remote_directory
            && let Ok(mut selected) = selected.lock()
            && selected.directory != directory
        {
            *selected = crate::api::PreviewBrowse {
                directory,
                ..Default::default()
            };
            if let Some(page) = &self.remote_page
                && let Ok(mut page) = page.lock()
            {
                *page = None;
            }
        }
    }

    pub(super) fn take_handoff_focus(&self, snapshot: &Arc<Snapshot>) -> Option<EntryId> {
        let mut focus = self.handoff_focus.as_ref()?.lock().ok()?;
        let (published, id) = focus.as_ref()?.ready.as_ref()?;
        if !Arc::ptr_eq(published, snapshot) {
            return None;
        }
        let id = *id;
        *focus = None;
        Some(id)
    }

    pub fn browse_remote_page(&self, next: bool) -> bool {
        // The page and its IDs are not usable until the matching snapshot is
        // installed in the map. In particular, a keypress between publishing
        // and applying a handoff must not change the pending cursor.
        if self
            .handoff_focus
            .as_ref()
            .is_some_and(|focus| focus.lock().map_or(true, |focus| focus.is_some()))
        {
            return false;
        }
        let (Some(selected), Some(page)) = (&self.remote_directory, &self.remote_page) else {
            return false;
        };
        let (Ok(mut selected), Ok(mut page)) = (selected.lock(), page.lock()) else {
            return false;
        };
        let Some(current) = page.as_ref() else {
            return false;
        };
        let cursor = if next {
            current.page.next
        } else {
            current.page.previous
        };
        let Some(cursor) = cursor else { return false };
        selected.after = next.then_some(cursor);
        selected.before = (!next).then_some(cursor);
        *page = None;
        true
    }

    pub fn has_remote_pages(&self) -> bool {
        self.remote_page.as_ref().is_some_and(|page| {
            page.lock().is_ok_and(|page| {
                page.as_ref()
                    .is_some_and(|page| page.page.next.is_some() || page.page.previous.is_some())
            })
        })
    }

    pub fn has_remote_page(&self) -> bool {
        self.remote_page
            .as_ref()
            .is_some_and(|page| page.lock().is_ok_and(|page| page.is_some()))
    }

    pub fn is_remote_refresh(&self) -> bool {
        self.remote_directory.is_some()
    }

    /// Display a direct-MFT directory while it loads and revalidate the
    /// service instance on navigation.
    pub fn start_direct(client: crate::api::Client, root: PathBuf, live: bool) -> io::Result<Self> {
        Self::start_direct_source(client, root, live, false)
    }

    /// Open a socket-free local MFT source without starting a refresh.
    pub fn start_local_direct(client: crate::api::Client, root: PathBuf) -> io::Result<Self> {
        Self::start_direct_source(client, root, false, true)
    }

    fn start_direct_source(
        client: crate::api::Client,
        root: PathBuf,
        live: bool,
        local: bool,
    ) -> io::Result<Self> {
        Self::start_direct_source_with_limits(client, root, live, local, None)
    }

    pub(super) fn start_direct_source_with_limits(
        client: crate::api::Client,
        root: PathBuf,
        live: bool,
        local: bool,
        limits: Option<(usize, usize)>,
    ) -> io::Result<Self> {
        use crate::api::source::{DirectMftPageSource, IncrementalDirectorySource};
        let root_kind = if local {
            LoadingKind::LocalMftRoot
        } else {
            LoadingKind::RemoteMftRoot
        };
        let directory_kind = if local {
            LoadingKind::LocalMftDirectory
        } else {
            LoadingKind::RemoteMftDirectory
        };
        let placeholder = Self::placeholder(&root)?;
        let initial = LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: root_kind,
                completed: 0,
                total: None,
            },
            active: true,
            following: live,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let remote_directory = Arc::new(Mutex::new(crate::api::PreviewBrowse::default()));
        let requested = remote_directory.clone();
        let remote_page = Some(Arc::new(Mutex::new(None)));
        let paged_output = remote_page.clone();
        let handoff_focus = Arc::new(Mutex::new(None));
        let pending_focus = handoff_focus.clone();
        thread::Builder::new().name("zdirstat-direct-map".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => { updates.send_modify(|state| { state.active = false; state.problem = Some(error.to_string()); }); return; }
            };
            let mut backoff = Duration::from_millis(250);
            let mut last_browse_path = None::<PathBuf>;
            loop {
                let result: Result<(), DirectFeedError> = runtime.block_on(async {
                    let tracker = LoadingTracker::new(root_kind);
                    let opening = client.wait_for_direct_mft_directory(&root, 1_000_000, &tracker, || cancelled.load(Ordering::Acquire));
                    tokio::pin!(opening);
                    let handle = loop {
                        tokio::select! {
                            result = &mut opening => {
                                match result.map_err(|error| direct_open_error(error, local))? {
                                    Some(handle) => break handle,
                                    None if live => {
                                        let status = client.status().await.map_err(direct_feed_error)?;
                                        let mut candidates = status.roots.into_iter()
                                            .filter(|candidate| candidate.configured == Some(true))
                                            .filter_map(|candidate| crate::query::scope_in_root(&root, &candidate.root)
                                                .map(|scope| (candidate.root, scope)))
                                            .collect::<Vec<_>>();
                                        candidates.sort_by_key(|(root, _)| std::cmp::Reverse(root.components().count()));
                                        if let Some((walk_root, scope)) = candidates.first() {
                                            if candidates.get(1).is_some_and(|(other, _)| other != walk_root && other.components().count() == walk_root.components().count()) {
                                                return Err(DirectFeedError::Fatal("ambiguous configured roots for walk fallback".into()));
                                            }
                                            return Err(DirectFeedError::Walk { root: walk_root.clone(), scope: scope.clone() });
                                        }
                                        return Err(DirectFeedError::Retry("direct MFT root is unavailable".into()));
                                    }
                                    None if local => return Err(local_direct_unavailable()),
                                    None => return Err(DirectFeedError::Retry("direct MFT root is unavailable".into())),
                                }
                            },
                            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                                let mut progress = tracker.progress();
                                if local && progress.kind == LoadingKind::RemoteMftRoot {
                                    progress.kind = LoadingKind::LocalMftRoot;
                                }
                                updates.send_if_modified(|state| { if state.progress == progress { false } else { state.progress = progress; true } });
                            }
                        }
                    };
                    let base = handle.id;
                    let partial_totals = local.then(|| Arc::new(super::direct_totals::DirectReadTotals::with_hardlink_settlement(&handle)));
                    let totals_progress = Arc::new(LoadingTracker::new(LoadingKind::LocalMftDirectory));
                    let mut totals_task = DirectTotalsTask(if local {
                        let reader = client.clone();
                        let scope = root.clone();
                        let progress = totals_progress.clone();
                        let observer = partial_totals.as_ref().expect("local totals observer").clone();
                        Some(tokio::spawn(async move {
                            crate::api::direct_snapshot::visit_existing_observed(&reader, &scope, progress.as_ref(), observer.as_ref()).await
                        }))
                    } else { None });
                    let mut final_totals_pending = false;
                    let mut totals_problem = None::<String>;
                    let mut next_totals_progress = tokio::time::Instant::now() + PREVIEW_INTERVAL;
                    let mut last_partial_version = 0;
                    let mut last_partial_epoch = None::<u64>;
                    let (live_tx, mut live_rx) = tokio::sync::mpsc::channel(8);
                    let invalid = Arc::new(AtomicBool::new(false));
                    let _live_task = if live {
                        let subscription = client.subscribe_direct_mft(&handle.root, &handle.instance).await.map_err(direct_feed_error)?;
                        if subscription.continuity() != handle.continuity { return Err(DirectFeedError::Retry("direct MFT continuity changed".into())); }
                        let events = futures_util::stream::unfold(subscription, |mut subscription| async move {
                            let event = subscription.recv().await;
                            Some((event, subscription))
                        });
                        Some(DirectLiveTask(tokio::spawn(forward_direct_live(events, live_tx, invalid.clone()))))
                    } else {
                        let _ = live_tx.try_send(Ok(ForwardedDirectEvent::Finished));
                        None
                    };
                    let mut source = match limits {
                        Some((entries, bytes)) => DirectMftPageSource::new_bounded(client.clone(), handle, 256, entries, bytes),
                        None if !live => DirectMftPageSource::new_bounded(client.clone(), handle, 256, 16_384, 16 * 1024 * 1024),
                        None => DirectMftPageSource::new(client.clone(), handle, 256),
                    }.map_err(direct_feed_error)?;
                    updates.send_modify(|state| {
                        state.progress = LoadingProgress { kind: directory_kind, completed: 0, total: None };
                    });
                    let desired = || requested.lock().map(|value| value.directory.unwrap_or(base)).map_err(|_| "direct MFT navigation state is unavailable".to_owned());
                    let mut finished = false;
                    let mut page_published_for = None::<EntryId>;
                    let mut stream_finished = false;
                    let mut scan_complete = false;
                    let mut queued = None;
                    let mut next_verify = tokio::time::Instant::now() + Duration::from_millis(500);
                    loop {
                        if cancelled.load(Ordering::Acquire) { return Ok(()); }
                        if invalid.load(Ordering::Acquire) { return Err(DirectFeedError::Retry("direct MFT stream invalidated or exceeded its bounded queue".into())); }
                        if totals_task.0.as_ref().is_some_and(|task| task.is_finished()) {
                            let task = totals_task.0.take().expect("finished totals task exists");
                            match task.await {
                                Ok(Ok(())) => {
                                    // The traversal can retry on a changed generation; never mix it
                                    // with a page whose original source has since been revoked.
                                    if !verify_direct_publication(source.verify(), &invalid, &cancelled).await? { return Ok(()); }
                                    final_totals_pending = true;
                                }
                                Ok(Err(error)) => totals_problem = Some(format!("MFT directory totals unavailable: {error}")),
                                Err(error) => totals_problem = Some(format!("MFT directory totals worker failed: {error}")),
                            }
                            if totals_problem.is_some() {
                                // An errored or panicked traversal has no publishable
                                // aggregate. Clear any previously shown lower bounds
                                // immediately, even if the next batch is not due yet.
                                if let Some(partial) = &partial_totals {
                                    crate::api::direct_snapshot::DirectReadObserver::invalidate(partial.as_ref());
                                    let page = updates.borrow().snapshot.clone();
                                    if page_published_for.is_some() && let Some(page) = page {
                                        let cleared = clear_direct_aggregate(&page)?;
                                        updates.send_modify(|state| {
                                            state.snapshot = Some(Arc::new(cleared));
                                            state.active = !finished;
                                            state.problem = totals_problem.clone();
                                        });
                                    } else {
                                        updates.send_modify(|state| { state.active = !finished; state.problem = totals_problem.clone(); });
                                    }
                                } else {
                                    updates.send_modify(|state| { state.active = !finished; state.problem = totals_problem.clone(); });
                                }
                            }
                        }
                        // Retry invalidation must not wait for the ordinary
                        // presentation gate or leave a prior attempt visible.
                        if totals_task.0.is_some() && let Some(partial) = &partial_totals
                            && clear_restarted_partial(partial, &mut last_partial_epoch, page_published_for.is_some(), &updates)? {
                            next_totals_progress = tokio::time::Instant::now() + PREVIEW_INTERVAL;
                        }
                        if final_totals_pending && tokio::time::Instant::now() >= next_totals_progress {
                            let current = source.directory_id();
                            let page = updates.borrow().snapshot.clone();
                            if desired()? == current && page_published_for == Some(current) && let Some(page) = page {
                                let partial = partial_totals.as_ref().ok_or_else(|| DirectFeedError::Fatal("local MFT totals are unavailable".into()))?;
                                let (enriched, epoch) = partial.project_cancellable(&page, &|| cancelled.load(Ordering::Acquire)).map_err(direct_feed_error)?;
                                if !verify_direct_publication(source.verify(), &invalid, &cancelled).await? { return Ok(()); }
                                if desired()? == current && partial.epoch() == epoch {
                                    updates.send_modify(|state| {
                                        state.snapshot = Some(Arc::new(enriched));
                                        state.active = !finished;
                                        state.problem = totals_problem.clone();
                                    });
                                    final_totals_pending = false;
                                }
                            }
                        }
                        if totals_task.0.is_some() && tokio::time::Instant::now() >= next_totals_progress {
                            if let Some(partial) = &partial_totals {
                                let version = partial.version();
                                let current = source.directory_id();
                                let page = updates.borrow().snapshot.clone();
                                if finished && version != last_partial_version && page_published_for == Some(current) && desired()? == current && let Some(page) = page {
                                    let (snapshot, epoch) = partial.project_cancellable(&page, &|| cancelled.load(Ordering::Acquire)).map_err(direct_feed_error)?;
                                    if !verify_direct_publication(source.verify(), &invalid, &cancelled).await? { return Ok(()); }
                                    if desired()? == current && partial.epoch() == epoch {
                                        updates.send_modify(|state| state.snapshot = Some(Arc::new(snapshot)));
                                        last_partial_version = version;
                                        last_partial_epoch = Some(epoch);
                                    }
                                }
                            }
                            let mut progress = totals_progress.progress();
                            progress.kind = LoadingKind::LocalMftDirectory;
                            updates.send_if_modified(|state| {
                                if state.progress == progress && state.active { false } else {
                                    state.progress = progress; state.active = true; true
                                }
                            });
                            next_totals_progress = tokio::time::Instant::now() + PREVIEW_INTERVAL;
                        }
                        let event = queued.take().or_else(|| live_rx.try_recv().ok());
                        if let Some(event) = event {
                            let event = match event {
                                Err(crate::api::Error::Disconnected) if scan_complete => {
                                    source.verify().await.map_err(direct_feed_error)?;
                                    stream_finished = true;
                                    continue;
                                }
                                other => other.map_err(direct_feed_error)?,
                            };
                            match event {
                                ForwardedDirectEvent::Batches(pending) => {
                                    let snapshot = match source.apply_live_ordered(pending.batches).await {
                                        Err(error) if direct_view_limit(&error) => return Err(DirectFeedError::PageExisting(Box::new(source.directory_entry().clone()))),
                                        result => result.map_err(direct_feed_error)?,
                                    };
                                    if let Some(snapshot) = snapshot {
                                        let current = source.directory_id();
                                        if desired()? != current { continue; }
                                        if !verify_direct_publication(source.verify(), &invalid, &cancelled).await? { return Ok(()); }
                                        if desired()? != current { continue; }
                                        last_browse_path = direct_browse_path(Some(&snapshot), Some(current), &root);
                                        let count = snapshot.entries().filter(|entry| entry.parent == Some(current)).count() as u64;
                                        updates.send_modify(|state| {
                                            state.snapshot = Some(Arc::new(snapshot));
                                            state.progress = LoadingProgress { kind: directory_kind, completed: count, total: finished.then_some(count) };
                                            state.problem = None;
                                        });
                                    }
                                }
                                ForwardedDirectEvent::Finished => { scan_complete = true; stream_finished = !live; },
                            }
                        } else if !stream_finished && live_rx.is_closed() {
                            return Err(DirectFeedError::Retry("direct MFT stream disconnected".into()));
                        }
                        let target = desired()?;
                        if target != source.directory_id() {
                            source = source.navigate_to(target).map_err(direct_feed_error)?.ok_or_else(|| "direct MFT navigation did not change".to_owned())?;
                            finished = false;
                            page_published_for = None;
                            updates.send_modify(|state| { state.active = true; state.problem = None; });
                        }
                        if finished {
                            if tokio::time::Instant::now() < next_verify {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                            let current = source.directory_id();
                            let verification = tokio::time::timeout(Duration::from_secs(5), source.verify());
                            tokio::pin!(verification);
                            loop {
                                tokio::select! {
                                    result = &mut verification => {
                                        result.map_err(|_| DirectFeedError::Retry("direct MFT verification timed out".to_owned()))?.map_err(direct_feed_error)?;
                                        next_verify = tokio::time::Instant::now() + Duration::from_millis(500);
                                        break;
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                                        if cancelled.load(Ordering::Acquire) { return Ok(()); }
                                        if invalid.load(Ordering::Acquire) { return Err(DirectFeedError::Retry("direct MFT stream invalidated or exceeded its bounded queue".into())); }
                                        if totals_task.0.is_some() && let Some(partial) = &partial_totals
                                            && clear_restarted_partial(partial, &mut last_partial_epoch, page_published_for.is_some(), &updates)? {
                                            next_totals_progress = tokio::time::Instant::now() + PREVIEW_INTERVAL;
                                        }
                                        if desired()? != current { break; }
                                    }
                                }
                            }
                            continue;
                        }
                        enum Step { Page(Result<Option<crate::api::source::DirectSnapshotPage>, crate::api::Error>), Navigate, Stop, StreamFailed(DirectFeedError) }
                        let current = source.directory_id();
                        let step = {
                            let next = source.next_snapshot();
                            tokio::pin!(next);
                            loop {
                                tokio::select! {
                                    page = &mut next => break Step::Page(page),
                                    event = live_rx.recv(), if !stream_finished && queued.is_none() => {
                                        match event {
                                            Some(Ok(event)) => queued = Some(Ok(event)),
                                            Some(Err(crate::api::Error::Disconnected)) if scan_complete => queued = Some(Err(crate::api::Error::Disconnected)),
                                            Some(Err(error)) => break Step::StreamFailed(direct_feed_error(error)),
                                            None => break Step::StreamFailed(DirectFeedError::Retry("direct MFT stream disconnected".into())),
                                        }
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                                        if cancelled.load(Ordering::Acquire) { break Step::Stop; }
                                        if invalid.load(Ordering::Acquire) { break Step::StreamFailed(DirectFeedError::Retry("direct MFT stream invalidated or exceeded its bounded queue".into())); }
                                        if totals_task.0.is_some() && let Some(partial) = &partial_totals {
                                            match clear_restarted_partial(partial, &mut last_partial_epoch, page_published_for.is_some(), &updates) {
                                                Ok(true) => next_totals_progress = tokio::time::Instant::now() + PREVIEW_INTERVAL,
                                                Ok(false) => {},
                                                Err(error) => break Step::StreamFailed(error),
                                            }
                                        }
                                        if desired()? != current { break Step::Navigate; }
                                    }
                                }
                            }
                        };
                        match step {
                            Step::Stop => return Ok(()),
                            Step::StreamFailed(error) => return Err(error),
                            Step::Navigate => {
                                let target = desired()?;
                                source = if target == current { source.restart() } else { source.navigate_to(target).and_then(|next| next.ok_or_else(|| crate::api::Error::Protocol("direct MFT navigation did not change".into()))) }.map_err(direct_feed_error)?;
                                finished = false;
                                page_published_for = None;
                                updates.send_modify(|state| { state.active = true; state.problem = None; });
                            }
                            Step::Page(Ok(Some(page))) => {
                                if desired()? != current { continue; }
                                if let Some(snapshot) = page.snapshot {
                                    if !verify_direct_publication(source.verify(), &invalid, &cancelled).await? { return Ok(()); }
                                    if desired()? != current { continue; }
                                    let snapshot = match &partial_totals {
                                        Some(partial) if totals_problem.is_none() => {
                                                let (snapshot, epoch) = partial.project_cancellable(&snapshot, &|| cancelled.load(Ordering::Acquire)).map_err(direct_feed_error)?;
                                            last_partial_epoch = Some(epoch);
                                            snapshot
                                        },
                                        _ => snapshot,
                                    };
                                    if totals_task.0.is_none() { final_totals_pending = false; }
                                    page_published_for = Some(current);
                                    if local { next_totals_progress = tokio::time::Instant::now() + PREVIEW_INTERVAL; }
                                    last_browse_path = direct_browse_path(Some(&snapshot), Some(current), &root);
                                    let count = snapshot.entries().filter(|entry| entry.parent == Some(current)).count() as u64;
                                    updates.send_modify(|state| {
                                        state.snapshot = Some(Arc::new(snapshot));
                                        if totals_task.0.is_none() { state.progress = LoadingProgress { kind: directory_kind, completed: count, total: (!page.has_more).then_some(count) }; }
                                        state.active = page.has_more || totals_task.0.is_some() || final_totals_pending;
                                        state.problem = totals_problem.clone();
                                    });
                                }
                                if !page.has_more { finished = true; updates.send_modify(|state| { state.active = totals_task.0.is_some() || final_totals_pending; }); }
                            }
                            Step::Page(Ok(None)) => { finished = true; updates.send_modify(|state| { state.active = totals_task.0.is_some() || final_totals_pending; }); }
                            Step::Page(Err(error)) if direct_view_limit(&error) => return Err(DirectFeedError::PageExisting(Box::new(source.directory_entry().clone()))),
                            Step::Page(Err(error)) => return Err(direct_feed_error(error)),
                        }
                    }
                });
                if cancelled.load(Ordering::Acquire) { break; }
                match result {
                    Ok(()) => break,
                    Err(DirectFeedError::Walk { root: walk_root, scope }) => {
                        let selected_scope = last_browse_path.as_ref()
                            .and_then(|path| crate::query::scope_in_root(path, &scope))
                            .unwrap_or(scope);
                        follow_walk_fallback(&client, &walk_root, &selected_scope, &placeholder, &updates, &cancelled);
                        break;
                    }
                    Err(DirectFeedError::PageExisting(target)) => {
                        if let Ok(mut focus) = pending_focus.lock() { *focus = Some(DirectHandoffFocus { target: *target, ready: None }); }
                        if let Ok(mut selected) = requested.lock() { *selected = crate::api::PreviewBrowse::default(); }
                        updates.send_modify(|state| { state.snapshot = Some(placeholder.clone()); state.active = true; state.problem = None; });
                        let page = paged_output.clone().expect("direct page state");
                        let mut retry = None;
                        match Self::start_existing_direct_paged_shared(client.clone(), root.clone(), requested.clone(), page, pending_focus.clone(), DirectPagingMode { page_limit: 256, local, live }) {
                            Ok(mut paged) => {
                                while !cancelled.load(Ordering::Acquire) {
                                    let (latest, closed) = paged.poll();
                                    if let Some(latest) = latest {
                                        if live && latest.following && !latest.active && latest.problem.is_some() { retry = latest.problem.clone(); }
                                        updates.send_replace(latest);
                                        if retry.is_some() { break; }
                                    }
                                    if closed { break; }
                                    thread::sleep(Duration::from_millis(50));
                                }
                            }
                            Err(error) => { if let Ok(mut focus) = pending_focus.lock() { *focus = None; } updates.send_modify(|state| { state.active = false; state.problem = Some(error.to_string()); }); }
                        }
                        if let Some(error) = retry {
                            if let Ok(mut selected) = requested.lock() { *selected = crate::api::PreviewBrowse::default(); }
                            updates.send_modify(|state| { state.snapshot = Some(retained_stale_view(state.snapshot.as_ref(), &placeholder)); state.active = true; state.following = true; state.problem = Some(format!("Stale view; reconnecting: {error}")); });
                            let deadline = Instant::now() + backoff;
                            while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
                                thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                            }
                            backoff = (backoff * 2).min(Duration::from_secs(5));
                            continue;
                        }
                        break;
                    }
                    Err(DirectFeedError::Fatal(error)) => {
                        updates.send_modify(|state| { state.snapshot = Some(placeholder.clone()); state.active = false; state.following = live; state.problem = Some(error); });
                        break;
                    }
                    Err(DirectFeedError::Retry(error)) => {
                        if !live {
                            updates.send_modify(|state| { state.snapshot = Some(placeholder.clone()); state.active = false; state.following = false; state.problem = Some(error); });
                            break;
                        }
                        if let Ok(mut selected) = requested.lock() {
                            let state = updates.borrow();
                            if let Some(path) = direct_browse_path(state.snapshot.as_deref(), selected.directory, &root) {
                                last_browse_path = Some(path);
                            }
                            *selected = crate::api::PreviewBrowse::default();
                        }
                        updates.send_modify(|state| {
                            state.snapshot = Some(retained_stale_view(state.snapshot.as_ref(), &placeholder));
                            state.authority = None;
                            state.remote_revision = None;
                            state.remote_follow = None;
                            state.paged_ready = None;
                            state.active = true; state.following = true;
                            state.progress = LoadingProgress { kind: root_kind, completed: 0, total: None };
                            state.problem = Some(format!("Stale view; reconnecting: {error}"));
                        });
                        let deadline = Instant::now() + backoff;
                        while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                    }
                }
            }
        })?;
        Ok(Self {
            view,
            stop,
            remote_directory: Some(remote_directory),
            remote_page,
            handoff_focus: Some(handoff_focus),
        })
    }

    /// Spill a large existing direct-MFT view to a private, paged preview.
    /// This reads the current source without asking it to start a scan.
    #[cfg(test)]
    fn start_local_direct_paged(client: crate::api::Client, root: PathBuf) -> io::Result<Self> {
        Self::start_existing_direct_paged_shared(
            client,
            root,
            Arc::new(Mutex::new(crate::api::PreviewBrowse::default())),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            DirectPagingMode {
                page_limit: 1,
                local: true,
                live: false,
            },
        )
    }

    fn start_existing_direct_paged_shared(
        mut client: crate::api::Client,
        root: PathBuf,
        remote_directory: Arc<Mutex<crate::api::PreviewBrowse>>,
        remote_page: Arc<Mutex<Option<crate::api::PreviewDirectoryPage>>>,
        handoff_focus: Arc<Mutex<Option<DirectHandoffFocus>>>,
        mode: DirectPagingMode,
    ) -> io::Result<Self> {
        let DirectPagingMode {
            page_limit,
            local,
            live,
        } = mode;
        let stage_owner = if client.direct_stage_directory().is_none() {
            let owner = Arc::new(crate::index::preview::PreviewDirectory::create(None)?);
            client = client.with_direct_stage_directory(owner.path().to_owned());
            Some(owner)
        } else {
            None
        };
        let placeholder = Self::placeholder(&root)?;
        let initial = LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: if local {
                    LoadingKind::LocalMftDirectory
                } else {
                    LoadingKind::RemoteMftDirectory
                },
                completed: 0,
                total: None,
            },
            active: true,
            following: live,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let requested = remote_directory.clone();
        let published_page = remote_page.clone();
        let pending_focus = handoff_focus.clone();
        thread::Builder::new().name("zdirstat-direct-paged".into()).spawn(move || {
            let _stage_owner = stage_owner;
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => { updates.send_modify(|state| { state.active = false; state.problem = Some(error.to_string()); }); return; }
            };
            let result: Result<(), crate::api::Error> = runtime.block_on(async {
                let observer = Arc::new(ExistingDirectPreview::default());
                let tracker = Arc::new(LoadingTracker::new(if local { LoadingKind::LocalMftDirectory } else { LoadingKind::RemoteMftDirectory }));
                // Subscribe before opening pages so a gap, changed instance, or
                // invalidation fences the entire staged view.
                let (live_tx, mut live_rx) = tokio::sync::mpsc::channel(8);
                let live_invalid = Arc::new(AtomicBool::new(false));
                let mut expected = None;
                let _live_task = if live {
                    let handle = client.wait_for_direct_mft_directory(&root, 1_000_000, tracker.as_ref(), || cancelled.load(Ordering::Acquire)).await?.ok_or(crate::api::Error::DirectUnavailable)?;
                    let subscription = client.subscribe_direct_mft(&handle.root, &handle.instance).await?;
                    if subscription.continuity() != handle.continuity { return Err(crate::api::Error::DirectResnapshot); }
                    expected = Some(handle);
                    let events = futures_util::stream::unfold(subscription, |mut subscription| async move {
                        let event = subscription.recv().await;
                        Some((event, subscription))
                    });
                    Some(DirectLiveTask(tokio::spawn(forward_direct_live(events, live_tx, live_invalid.clone()))))
                } else { None };
                let reader = client.clone();
                let scope = root.clone();
                let task_observer = observer.clone();
                let task_tracker = tracker.clone();
                let mut task = DirectTotalsTask(Some(tokio::spawn(async move {
                    crate::api::direct_snapshot::visit_existing_observed(&reader, &scope, task_tracker.as_ref(), task_observer.as_ref()).await
                })));
                let mut epoch = observer.epoch();
                let mut displayed = None;
                let mut finished = false;
                let mut discovery_finished = false;
                let mut stream_open = live;
                let mut pending = PendingDirectFollow::default();
                let mut next_publication = tokio::time::Instant::now();
                let mut tick = tokio::time::interval(Duration::from_millis(50));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    if cancelled.load(Ordering::Acquire) { return Ok(()); }
                    if live_invalid.load(Ordering::Acquire) { return Err(crate::api::Error::DirectResnapshot); }
                    while stream_open {
                        match live_rx.try_recv() {
                            Ok(Ok(ForwardedDirectEvent::Finished)) => discovery_finished = true,
                            Ok(Ok(ForwardedDirectEvent::Batches(batches))) if discovery_finished => {
                                for (entries, directories) in batches.batches { pending.push(entries, directories)?; }
                            }
                            Ok(Ok(ForwardedDirectEvent::Batches(_))) => {},
                            Ok(Err(crate::api::Error::Disconnected)) if discovery_finished => stream_open = false,
                            Ok(Err(error)) => return Err(error),
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Err(crate::api::Error::DirectResnapshot),
                        }
                    }
                    if task.0.as_ref().is_some_and(|task| task.is_finished()) {
                        let result = task.0.take().expect("finished task exists").await
                            .map_err(|error| crate::api::Error::Protocol(format!("direct MFT paging worker failed: {error}")))?;
                        result?;
                        finished = true;
                    }
                    let next_epoch = observer.epoch();
                    if next_epoch != epoch {
                        epoch = next_epoch;
                        displayed = None;
                        let old_directory = published_page.lock().map_err(|_| crate::api::Error::DirectResnapshot)?.as_ref().map(|page| page.page.directory.entry.clone());
                        {
                            let mut focus = pending_focus.lock().map_err(|_| crate::api::Error::DirectResnapshot)?;
                            if let Some(focus) = focus.as_mut() { focus.ready = None; }
                            else if let Some(target) = old_directory.filter(|entry| entry.parent.is_some()) {
                                *focus = Some(DirectHandoffFocus { target, ready: None });
                            }
                        }
                        *requested.lock().map_err(|_| crate::api::Error::DirectResnapshot)? = crate::api::PreviewBrowse::default();
                        *published_page.lock().map_err(|_| crate::api::Error::DirectResnapshot)? = None;
                        updates.send_modify(|state| { state.snapshot = Some(placeholder.clone()); state.paged_ready = None; state.active = true; });
                    }
                    if tokio::time::Instant::now() >= next_publication {
                    next_publication = tokio::time::Instant::now() + PREVIEW_INTERVAL;
                    if finished && !pending.batches.is_empty() {
                        observer.follow(&mut pending)?;
                    }
                    let mut progress = tracker.progress();
                    if local {
                        progress.kind = match progress.kind {
                            LoadingKind::RemoteMftRoot => LoadingKind::LocalMftRoot,
                            LoadingKind::RemoteMftDirectory => LoadingKind::LocalMftDirectory,
                            kind => kind,
                        };
                    }
                    updates.send_if_modified(|state| {
                        if state.progress == progress { false } else { state.progress = progress; true }
                    });
                    if let Some((publication_epoch, handle, pinned)) = observer.publish()? {
                        if let Some(expected) = &expected && (expected.root != handle.root || expected.instance != handle.instance || expected.path != handle.path || expected.id != handle.id || expected.continuity != handle.continuity) { return Err(crate::api::Error::DirectResnapshot); }
                        let target = pending_focus.lock().map_err(|_| crate::api::Error::DirectResnapshot)?.as_ref().filter(|focus| focus.ready.is_none()).map(|focus| focus.target.clone());
                        if let Some(target) = target {
                            let root_entry = pinned.directory_for_path(&handle.path)
                                .map_err(|error| crate::api::Error::Protocol(format!("direct MFT root: {error}")))?
                                .ok_or(crate::api::Error::DirectResnapshot)?;
                            let root_id = root_entry.entry.id;
                            let matches = if target.path == handle.path { Some(root_entry.clone()) }
                            else if target.object.is_some() && target.path.starts_with(&handle.path) {
                                pinned.directory_for_path(&target.path).map_err(|error| crate::api::Error::Protocol(format!("direct MFT selection: {error}")))?
                            } else { Some(root_entry.clone()) };
                            let selected_entry = match matches {
                                Some(entry) if target.path == handle.path || same_handoff_directory(&target, &entry.entry) => entry,
                                Some(_) => root_entry,
                                None if finished => root_entry,
                                None => { drop(pinned); tokio::time::sleep(Duration::from_millis(50)).await; continue; }
                            };
                            let mut selected = requested.lock().map_err(|_| crate::api::Error::DirectResnapshot)?;
                            *selected = crate::api::PreviewBrowse { directory: (selected_entry.entry.id != root_id).then_some(selected_entry.entry.id), ..Default::default() };
                        }
                        let selected = *requested.lock().map_err(|_| crate::api::Error::DirectResnapshot)?;
                        let key = (publication_epoch, pinned.revision, selected);
                        let publication = if displayed == Some(key) { None } else {
                            let page = pinned.directory(selected.directory, selected.after, selected.before, page_limit)
                                .map_err(|error| crate::api::Error::Protocol(format!("direct MFT page: {error}")))?
                                .ok_or(crate::api::Error::DirectResnapshot)?;
                            let page = crate::api::PreviewDirectoryPage {
                                ancestors: page.ancestors,
                                page: crate::api::DirectoryPage {
                                    watermark: pinned.revision, reference_at: page.reference_at,
                                    directory: page.directory, children: page.children, next: page.next, previous: page.previous,
                                },
                            };
                            let snapshot = provisional_page_snapshot(page.clone())
                                .map_err(|error| crate::api::Error::Protocol(format!("direct MFT page: {error}")))?;
                            Some((page, snapshot))
                        };
                        let verification = verify_direct_publication(client.verify_direct_mft_root(&handle.root, &handle.instance), &observer.invalid, &cancelled);
                        tokio::pin!(verification);
                        let verification = loop { tokio::select! {
                            result = &mut verification => break result,
                            _ = tokio::time::sleep(Duration::from_millis(25)) => if live_invalid.load(Ordering::Acquire) { return Err(crate::api::Error::DirectResnapshot); },
                        }};
                        match verification {
                            Ok(true) => {},
                            Ok(false) => return Ok(()),
                            Err(DirectFeedError::Retry(_)) if observer.epoch() != publication_epoch => continue,
                            Err(DirectFeedError::Retry(_)) => return Err(crate::api::Error::DirectResnapshot),
                            Err(error) => return Err(crate::api::Error::Protocol(format!("direct MFT verification failed: {error:?}"))),
                        }
                        let selected_now = requested.lock().map_err(|_| crate::api::Error::DirectResnapshot)?;
                        if !live_invalid.load(Ordering::Acquire) && observer.epoch() == publication_epoch && *selected_now == selected {
                            if let Some((page, snapshot)) = publication {
                                let focus_id = page.page.directory.entry.id;
                                let snapshot = Arc::new(snapshot);
                                if let Some(focus) = pending_focus.lock().map_err(|_| crate::api::Error::DirectResnapshot)?.as_mut() {
                                    focus.ready = Some((snapshot.clone(), focus_id));
                                }
                                *published_page.lock().map_err(|_| crate::api::Error::DirectResnapshot)? = Some(page);
                                updates.send_modify(|state| {
                                    state.snapshot = Some(snapshot);
                                    state.paged_ready = None;
                                    state.progress = progress;
                                    state.active = !finished;
                                    state.problem = None;
                                });
                                displayed = Some(key);
                            } else {
                                updates.send_if_modified(|state| {
                                    if state.active == !finished { false } else { state.active = !finished; true }
                                });
                            }
                        }
                    }
                    }
                    tokio::select! {
                        _ = tick.tick() => {},
                        _ = async { while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; } } => return Ok(()),
                    }
                }
            });
            if !cancelled.load(Ordering::Acquire) && let Err(error) = result {
                let detail = error.to_string();
                let retryable = matches!(direct_feed_error(error), DirectFeedError::Retry(_));
                if let Ok(mut page) = published_page.lock() { *page = None; }
                if let Ok(mut focus) = pending_focus.lock() { *focus = None; }
                updates.send_modify(|state| { state.snapshot = Some(if live { retained_stale_view(state.snapshot.as_ref(), &placeholder) } else { placeholder.clone() }); state.paged_ready = None; state.active = false; state.following = live && retryable; state.problem = Some(detail); });
            }
        })?;
        Ok(Self {
            view,
            stop,
            remote_directory: Some(remote_directory),
            remote_page: Some(remote_page),
            handoff_focus: Some(handoff_focus),
        })
    }

    /// Show only observations received from a freshly restarted direct source.
    pub fn start_direct_refresh(
        client: crate::api::Client,
        requested: PathBuf,
    ) -> io::Result<Self> {
        use crate::api::direct_live::DirectLiveEvent;
        let placeholder = Self::placeholder(&requested)?;
        let initial = LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::RemoteMftRoot,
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
        let remote_directory = Arc::new(Mutex::new(crate::api::PreviewBrowse::default()));
        let remote_page = Arc::new(Mutex::new(None));
        let fallback_directory = Arc::clone(&remote_directory);
        let fallback_page = Arc::clone(&remote_page);
        thread::Builder::new().name("zdirstat-direct-refresh".into()).spawn(move || {
            let mut state = updates.borrow().clone();
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => { state.active = false; state.problem = Some(error.to_string()); updates.send_replace(state); return; }
            };
            let mut backoff = Duration::from_millis(250);
            loop {
            let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = runtime.block_on(async {
                let tracker = LoadingTracker::new(LoadingKind::RemoteMftRoot);
                let opening = client.start_fresh_direct_mft(&requested, &tracker, || cancelled.load(Ordering::Acquire));
                tokio::pin!(opening);
                let (root, scope, mut stream) = loop {
                    tokio::select! {
                        result = &mut opening => break result?,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {
                            if cancelled.load(Ordering::Acquire) { return Err("refresh cancelled".into()); }
                            state.progress = tracker.progress();
                            updates.send_replace(state.clone());
                        }
                    }
                };
                if stream.continuity() == crate::api::direct_mft::DirectContinuity::Unknown {
                    return Err("direct MFT continuity is unavailable".into());
                }
                state.problem = None;
                updates.send_replace(state.clone());
                let instance = stream.instance().to_owned();
                let mut preview = crate::api::direct_preview::DirectPreview::new(root.clone(), scope)?;
                let mut next = Instant::now();
                loop {
                    let event = tokio::select! {
                        result = stream.recv() => result?,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {
                            if cancelled.load(Ordering::Acquire) { return Err("refresh cancelled".into()); }
                            continue;
                        }
                    };
                    let finished = match event {
                        DirectLiveEvent::Batch { entries, directories, .. } => { preview.ingest(&entries, &directories)?; false }
                        DirectLiveEvent::Finished { .. } => true,
                        DirectLiveEvent::Invalidated { .. } => return Err(crate::api::Error::DirectResnapshot.into()),
                    };
                    if finished || Instant::now() >= next {
                        if finished { client.verify_direct_mft_root(&root, &instance).await?; }
                        let available = preview.publish()?;
                        state.progress = LoadingProgress { kind: LoadingKind::Files, completed: preview.files(), total: finished.then_some(preview.files()) };
                        if available && state.paged_ready.is_none() {
                            state.snapshot = None;
                            state.paged_ready = Some(PagedLocalReady {
                                database: preview.database(), root: preview.scope().to_owned(), revision: preview.revision(),
                                preview: Some(preview.owner()), database_owner: None, opened: None,
                            });
                        }
                        state.active = !finished;
                        state.following = finished;
                        updates.send_replace(state.clone());
                        if finished {
                            if !available { return Err("requested directory was not observed during the refresh".into()); }
                            break;
                        }
                        next = Instant::now() + PREVIEW_INTERVAL;
                    }
                }
                // Keep the provisional result fenced to its source after the
                // first scan finishes. A changed source invalidates the view.
                let mut stream_open = true;
                let mut pending = PendingDirectFollow::default();
                let mut tick = tokio::time::interval(PREVIEW_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await;
                loop {
                    tokio::select! {
                        event = stream.recv(), if stream_open => {
                            match event {
                                Err(crate::api::Error::Disconnected) => {
                                    client.verify_direct_mft_root(&root, &instance).await?;
                                    stream_open = false;
                                }
                                Err(error) => return Err(error.into()),
                                Ok(DirectLiveEvent::Batch { entries, directories, .. }) => {
                                    pending.push(entries, directories)?;
                                }
                                Ok(_) => return Err(crate::api::Error::DirectResnapshot.into()),
                            }
                        }
                        _ = tick.tick() => {
                            if cancelled.load(Ordering::Acquire) { return Ok(()); }
                            client.verify_direct_mft_root(&root, &instance).await?;
                            let applied = match pending.apply(&mut preview) {
                                Ok(applied) => applied,
                                Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(crate::api::Error::DirectResnapshot.into()),
                                Err(error) => return Err(error.into()),
                            };
                            if applied {
                                client.verify_direct_mft_root(&root, &instance).await?;
                                if !preview.publish()? { return Err("requested directory disappeared from the refresh".into()); }
                                state.progress = LoadingProgress { kind: LoadingKind::Files, completed: preview.files(), total: Some(preview.files()) };
                                updates.send_replace(state.clone());
                            }
                        }
                    }
                }
            });
            if cancelled.load(Ordering::Acquire) { return; }
            if let Err(error) = result {
                let retry = error.downcast_ref::<crate::api::Error>().is_some_and(|error| matches!(error,
                    crate::api::Error::DirectUnavailable | crate::api::Error::DirectRestartFailed(_)
                    | crate::api::Error::DirectResnapshot | crate::api::Error::DirectStarting { .. }
                    | crate::api::Error::Disconnected | crate::api::Error::Timeout
                    | crate::api::Error::Transport(_)
                    | crate::api::Error::Response { status: 404 | 409 | 429 | 503, .. }
                ));
                state.snapshot = Some(placeholder.clone());
                state.paged_ready = None;
                state.remote_revision = None;
                state.active = retry;
                state.following = false;
                state.progress = LoadingProgress { kind: LoadingKind::RemoteMftRoot, completed: 0, total: None };
                state.problem = Some(if retry { format!("Reconnecting: {error}") } else { error.to_string() });
                updates.send_replace(state.clone());
                if !retry { return; }
                if runtime.block_on(async { tokio::time::timeout(Duration::from_secs(5), client.configured_refresh_scope(&requested)).await }).ok().and_then(Result::ok).flatten().is_some() {
                    match Self::start_remote_refresh_shared(client.clone(), requested.clone(), Arc::clone(&fallback_directory), Arc::clone(&fallback_page), false) {
                        Ok(mut fallback) => {
                            while !cancelled.load(Ordering::Acquire) {
                                let (latest, closed) = fallback.poll();
                                if let Some(latest) = latest { updates.send_replace(latest); }
                                if closed { break; }
                                thread::sleep(Duration::from_millis(50));
                            }
                        }
                        Err(error) => { state.active = false; state.problem = Some(error.to_string()); updates.send_replace(state); }
                    }
                    return;
                }
                let deadline = Instant::now() + backoff;
                while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
            } else {
                return;
            }
            }
        })?;
        Ok(Self {
            view,
            stop,
            remote_directory: Some(remote_directory),
            remote_page: Some(remote_page),
            handoff_focus: None,
        })
    }

    /// Show only the observations from one admitted remote refresh.
    pub fn start_remote_refresh(client: crate::api::Client, root: PathBuf) -> io::Result<Self> {
        Self::start_remote_refresh_shared(
            client,
            root,
            Arc::new(Mutex::new(crate::api::PreviewBrowse::default())),
            Arc::new(Mutex::new(None)),
            false,
        )
    }

    pub fn start_remote_initial(client: crate::api::Client, root: PathBuf) -> io::Result<Self> {
        Self::start_remote_refresh_shared(
            client,
            root,
            Arc::new(Mutex::new(crate::api::PreviewBrowse::default())),
            Arc::new(Mutex::new(None)),
            true,
        )
    }

    fn start_remote_refresh_shared(
        client: crate::api::Client,
        root: PathBuf,
        remote_directory: Arc<Mutex<crate::api::PreviewBrowse>>,
        remote_page: Arc<Mutex<Option<crate::api::PreviewDirectoryPage>>>,
        initial_scan: bool,
    ) -> io::Result<Self> {
        let placeholder = Self::placeholder(&root)?;
        let initial = LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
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
        let requested_directory = remote_directory.clone();
        let selected_directory = remote_directory.clone();
        let published_page = remote_page.clone();
        thread::Builder::new().name("zdirstat-remote-refresh".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    updates.send_modify(|state| { state.active = false; state.problem = Some(error.to_string()); });
                    return;
                }
            };
            let selected_scope = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(5), client.configured_refresh_scope(&root)).await });
            let (refresh_root, selected_scope) = match selected_scope {
                Ok(Ok(Some(value))) => value,
                Ok(Ok(None)) => { updates.send_modify(|state| { state.active = false; state.problem = Some("requested directory is outside configured refresh roots".into()); }); return; }
                Ok(Err(error)) => { updates.send_modify(|state| { state.active = false; state.problem = Some(error.to_string()); }); return; }
                Err(_) => { updates.send_modify(|state| { state.active = false; state.problem = Some("timed out resolving the configured refresh root".into()); }); return; }
            };
            let mut preview_epoch = None;
            let result = runtime.block_on(async {
                tokio::select! {
                    result = async {
                        let publish = |update| {
                        if matches!(&update, crate::api::ForcedRefreshUpdate::Committed { .. }) {
                            return;
                        }
                        updates.send_modify(|state| match update {
                            crate::api::ForcedRefreshUpdate::Committed { .. } => {}
                            crate::api::ForcedRefreshUpdate::Progress(progress) => state.progress = progress,
                            crate::api::ForcedRefreshUpdate::Preview(snapshot) => {
                                preview_epoch = None;
                                if let Ok(mut page) = published_page.lock() { *page = None; }
                                let files = snapshot.entries().filter(|entry| entry.kind == EntryKind::File).count();
                                if state.progress.kind != LoadingKind::RecheckingFiles {
                                    state.progress.kind = LoadingKind::Files;
                                    state.progress.completed = files as u64;
                                    state.progress.total = None;
                                }
                                let scoped = snapshot.entries().find(|entry| entry.path == selected_scope).and_then(|entry| snapshot.subtree(entry.id));
                                state.snapshot = Some(scoped.map(Arc::new).unwrap_or_else(|| placeholder.clone()));
                                state.problem = None;
                            }
                            crate::api::ForcedRefreshUpdate::Clear => {
                                preview_epoch = None;
                                if let Ok(mut page) = published_page.lock() { *page = None; }
                                state.clear_remote_preview(&placeholder);
                            }
                            crate::api::ForcedRefreshUpdate::Paged { descriptor: paged, mut page, page_request, .. } => {
                                let mut directory_changed = false;
                                if page_request.is_none() {
                                    page = None;
                                }
                                if let (Ok(mut selected), Ok(mut current)) =
                                    (selected_directory.lock(), published_page.lock())
                                {
                                    if preview_epoch != Some(paged.epoch) { *current = None; }
                                    if let Some(request) = page_request {
                                        if *selected != request {
                                            page = None;
                                        } else if page.as_ref().is_some_and(|page| page.page.children.is_empty())
                                            && (request.after.is_some() || request.before.is_some()) {
                                            selected.after = None;
                                            selected.before = None;
                                            page = None;
                                        }
                                    }
                                    if let (Some(previous), Some(next), Some(request)) =
                                        (current.as_ref(), page.as_ref(), page_request)
                                        && request.directory.is_some()
                                    {
                                        directory_changed = !same_preview_directory(
                                            &previous.page.directory, &next.page.directory,
                                        );
                                    }
                                    if directory_changed {
                                        *current = None;
                                        page = None;
                                        *selected = crate::api::PreviewBrowse::default();
                                    }
                                    if let Some(page) = &page { *current = Some(page.clone()); }
                                } else {
                                    page = None;
                                }
                                if directory_changed {
                                    state.clear_remote_preview(&placeholder);
                                }
                                state.apply_remote_page(&placeholder, &mut preview_epoch, paged, page, Some(&selected_scope));
                                if directory_changed {
                                    state.problem = Some("Scan preview directory changed; returning to root".into());
                                }
                            }
                            crate::api::ForcedRefreshUpdate::Verifying { checked } => {
                                state.progress.kind = LoadingKind::RemoteIndex;
                                state.progress.completed = checked;
                                state.progress.total = None;
                            }
                            crate::api::ForcedRefreshUpdate::Problem(problem) => state.problem = Some(problem),
                        });
                        };
                        if initial_scan {
                            crate::api::stream_initial_scan_browsing(&client, &refresh_root, &selected_scope, requested_directory, publish).await
                        } else {
                            crate::api::stream_forced_refresh_browsing(&client, &refresh_root, requested_directory, &selected_scope, publish).await
                        }
                    } => Some(result),
                    _ = async {
                        while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; }
                    } => None,
                }
            });
            if let Some(result) = result {
                if initial_scan {
                    let initial = match result {
                        Ok(crate::api::ForcedRefreshResult::Paged { root: finished_root, .. }) if finished_root == refresh_root => {
                            runtime.block_on(async {
                                tokio::select! {
                                    result = async {
                                        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                                        loop {
                                            match client.existing_index_directory(&selected_scope, &selected_scope, true, true).await {
                                                Err(error) if error.watermark_changed() && tokio::time::Instant::now() < deadline => {
                                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                                }
                                                result => break result,
                                            }
                                        }
                                    } => result,
                                    _ = async { while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; } } => Err(crate::api::Error::Cancelled),
                                }
                            }).map_err(|error| error.to_string()).and_then(|value| value.ok_or_else(|| "requested indexed directory is unavailable".to_owned()))
                        }
                        Ok(_) => Err("initial scan returned a different root".to_owned()),
                        Err(error) => Err(error),
                    };
                    updates.send_modify(|state| {
                        state.active = false;
                        match initial {
                            Ok(initial) if dunce::simplified(&initial.source.path) == dunce::simplified(&refresh_root) => {
                                state.snapshot = Some(placeholder.clone());
                                state.remote_revision = None;
                                state.remote_follow = Some(RemoteFollow { client: None, root: refresh_root.clone(), directory: Some(initial.directory.id), live_canonical: None, direct: None, refresh_probe: None, revision: None, initial: Some(initial) });
                                state.problem = None;
                            }
                            Ok(_) => state.problem = Some("requested directory moved to a different indexed root".into()),
                            Err(error) => state.problem = Some(error),
                        }
                    });
                    return;
                }
                let resolved = match &result {
                    Ok(crate::api::ForcedRefreshResult::Paged { root: finished_root, watermark }) if finished_root == &refresh_root => {
                        runtime.block_on(async {
                            tokio::select! {
                                result = client.resolve_directory_scope(&refresh_root, &selected_scope, *watermark, 4096) => result,
                                _ = async { while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; } } => Err(crate::api::Error::Cancelled),
                            }
                        })
                            .map_err(|error| error.to_string())
                            .and_then(|id| id.ok_or_else(|| "requested directory was not observed during the refresh".to_owned()))
                    }
                    Ok(crate::api::ForcedRefreshResult::Snapshot { snapshot, .. }) => snapshot.entries()
                        .find(|entry| entry.path == selected_scope && entry.kind == EntryKind::Directory).map(|entry| entry.id)
                        .ok_or_else(|| "requested directory was not observed during the refresh".to_owned()),
                    _ => Err("completed refresh returned a different root".to_owned()),
                };
                updates.send_modify(|state| {
                    state.active = false;
                    match (result, resolved) {
                        (Ok(crate::api::ForcedRefreshResult::Snapshot { snapshot, watermark }), Ok(directory)) => {
                            let scoped = snapshot.subtree(directory);
                            if let Some(scoped) = scoped.filter(|snapshot| !snapshot.entries().any(|entry| entry.stale)) {
                                state.snapshot = Some(Arc::new(scoped));
                                state.remote_revision = Some(watermark);
                                state.remote_follow = Some(RemoteFollow { client: None, root: refresh_root.clone(), directory: Some(directory), live_canonical: None, direct: None, refresh_probe: None, revision: Some(watermark), initial: None });
                                state.problem = None;
                            } else {
                                state.snapshot = Some(placeholder.clone());
                                state.problem = Some("refresh retained stale entries; a refreshed-only view is unavailable".into());
                            }
                        }
                        (Ok(crate::api::ForcedRefreshResult::Paged { watermark, .. }), Ok(directory)) => {
                            state.snapshot = Some(placeholder.clone());
                            state.remote_revision = Some(watermark);
                            state.remote_follow = Some(RemoteFollow { client: None, root: refresh_root.clone(), directory: Some(directory), live_canonical: None, direct: None, refresh_probe: None, revision: Some(watermark), initial: None });
                            state.problem = None;
                        }
                        (Err(error), _) | (_, Err(error)) => {
                            state.snapshot = Some(placeholder.clone());
                            state.problem = Some(error);
                        }
                    }
                });
            }
        })?;
        Ok(Self {
            view,
            stop,
            remote_directory: Some(remote_directory),
            remote_page: Some(remote_page),
            handoff_focus: None,
        })
    }

    /// Resolve an existing remote index after the terminal has opened.
    pub fn start_remote_existing(
        client: crate::api::Client,
        root: PathBuf,
        canonical: PathBuf,
        live: bool,
    ) -> io::Result<Self> {
        let initial = LocalScanView {
            snapshot: Some(Self::placeholder(&root)?),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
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
        thread::Builder::new().name("zdirstat-remote-index".into()).spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread().enable_all().build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| runtime.block_on(async {
                    tokio::select! {
                        result = async {
                            let supports = |path: PathBuf| {
                                let client = client.clone();
                                async move { matches!(tokio::time::timeout(Duration::from_millis(750), client.has_direct_mft_scope(&path)).await, Ok(Ok(true))) }
                            };
                            let direct = if supports(root.clone()).await { Some(root.clone()) }
                                else if canonical != root && supports(canonical.clone()).await { Some(canonical.clone()) }
                                else { None };
                            if let Some(path) = direct { Ok((Err(path), None)) }
                            else {
                                let existing = client.existing_index_directory(&root, &canonical, !live, !live).await;
                                if !live || matches!(&existing, Ok(Some(_))) {
                                    return existing.map(|existing| (Ok(existing), None));
                                }
                                // A separate server can bind before its local bridge has
                                // authenticated and advertised the indexer's roots.
                                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                                loop {
                                    let mut scope = client.configured_refresh_scope(&root).await?;
                                    if scope.is_none() && canonical != root {
                                        scope = client.configured_refresh_scope(&canonical).await?;
                                    }
                                    if let Some(scope) = scope {
                                        return Ok((Ok(None), Some(scope)));
                                    }
                                    if tokio::time::Instant::now() >= deadline {
                                        return match existing {
                                            Err(error) => Err(error),
                                            Ok(_) => Err(crate::api::Error::Protocol("no configured service root covers the requested directory".into())),
                                        };
                                    }
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                }
                            }
                        } => result.map_err(|error: crate::api::Error| error.to_string()),
                        _ = async { while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; } } => Err("loading cancelled".to_owned()),
                    }
                }));
            if cancelled.load(Ordering::Acquire) { return; }
            updates.send_modify(|state| {
                state.active = false;
                match result {
                    Ok((Ok(Some(initial)), _)) => {
                        state.remote_follow = Some(RemoteFollow { client: None,
                            root: initial.source.path.clone(), directory: Some(initial.directory.id),
                            live_canonical: live.then(|| initial.source.path.clone()), direct: None, refresh_probe: None, revision: None, initial: Some(initial),
                        });
                    }
                    Ok((Err(path), _)) => {
                        state.remote_follow = Some(RemoteFollow { client: None, root: path, directory: None,
                            live_canonical: None, direct: Some(live), refresh_probe: None, revision: None, initial: None });
                    }
                    Ok((Ok(None), Some((source, selected)))) if live && source != selected => {
                        state.remote_follow = Some(RemoteFollow { client: None, root: selected, directory: None,
                            live_canonical: None, direct: None, refresh_probe: Some(RemoteRefreshProbe::Initial), revision: None, initial: None });
                    }
                    Ok((Ok(None), _)) if live => {
                        state.remote_follow = Some(RemoteFollow { client: None, root, directory: None,
                            live_canonical: Some(canonical), direct: None, refresh_probe: None, revision: None, initial: None });
                    }
                    Ok((Ok(None), _)) => state.problem = Some("no committed indexed directory is available".into()),
                    Err(error) => state.problem = Some(error),
                }
            });
        })?;
        Ok(Self {
            view,
            stop,
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
        })
    }

    /// Choose a refresh provider after the terminal starts drawing.
    pub fn start_refresh_probe(client: crate::api::Client, root: PathBuf) -> io::Result<Self> {
        let initial = LocalScanView {
            snapshot: Some(Self::placeholder(&root)?),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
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
        thread::Builder::new().name("zdirstat-refresh-probe".into()).spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread().enable_all().build().map(|runtime| {
                runtime.block_on(async {
                    tokio::select! {
                        result = tokio::time::timeout(Duration::from_millis(750), client.has_direct_mft_scope(&root)) => matches!(result, Ok(Ok(true))),
                        _ = async { while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(50)).await; } } => false,
                    }
                })
            });
            if cancelled.load(Ordering::Acquire) { return; }
            updates.send_modify(|state| {
                state.active = false;
                match result {
                    Ok(direct) => state.remote_follow = Some(RemoteFollow { client: None, root, directory: None,
                        live_canonical: None, direct: None, refresh_probe: Some(if direct { RemoteRefreshProbe::Direct } else { RemoteRefreshProbe::Forced }), revision: None, initial: None }),
                    Err(error) => state.problem = Some(error.to_string()),
                }
            });
        })?;
        Ok(Self {
            view,
            stop,
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
        })
    }

    /// Open and resolve a read-only index without blocking the terminal thread.
    pub fn start_existing_index(
        root: PathBuf,
        database: PathBuf,
        access: super::terminal::LocalIndexAccess,
    ) -> io::Result<Self> {
        let initial = LocalScanView {
            snapshot: Some(Self::placeholder(&root)?),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::LocalIndex,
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
        thread::Builder::new()
            .name("zdirstat-local-index-open".into())
            .spawn(move || {
                let result = (|| -> Result<OpenedLocalIndexData, String> {
                    let local =
                        crate::api::LocalIndex::open(&database).map_err(|e| e.to_string())?;
                    let initial = local.resolve_directory(&root).map_err(|e| e.to_string())?;
                    let file_root = access
                        .file_actions
                        .then(|| (access.resolve)(&initial.directory.path))
                        .transpose()?;
                    let mut paths = access.cleanup_roots;
                    if access.trust_index {
                        let path = (access.resolve)(&initial.source.path)?;
                        if !paths.contains(&path) {
                            paths.push(path);
                        }
                    }
                    let cleanup_roots = paths
                        .iter()
                        .map(|p| crate::cleanup::NativeCleanupRoot::capture(p))
                        .collect::<io::Result<Vec<_>>>()
                        .map_err(|e| e.to_string())?;
                    Ok(OpenedLocalIndexData {
                        local,
                        initial,
                        file_root,
                        cleanup_roots,
                    })
                })();
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                updates.send_modify(|state| {
                    state.active = false;
                    match result {
                        Ok(opened) => {
                            state.paged_ready = Some(PagedLocalReady {
                                database,
                                root,
                                revision: opened.initial.revision,
                                preview: None,
                                database_owner: None,
                                opened: Some(Arc::new(Mutex::new(Some(opened)))),
                            });
                        }
                        Err(error) => state.problem = Some(error.to_string()),
                    }
                });
            })?;
        Ok(Self {
            view,
            stop,
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
        })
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
            remote_revision: None,
            remote_follow: None,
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
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: sized,
                                total: Some(found.max(sized)),
                            };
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
                                total: Some(found.max(sized)),
                            };
                            None
                        }
                        LoadingEvent::DiscoveryFinished {
                            generation: current,
                        } if *current == generation => {
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: sized,
                                total: Some(found.max(sized)),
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
                                total: Some(found.max(sized)),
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
        Ok(Self {
            view,
            stop,
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
        })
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
            remote_revision: None,
            remote_follow: None,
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
                let mut final_owner = database_owner;
                let mut final_database = database.clone();
                let may_reuse_preview = final_owner.is_some() && !ntfs_mft;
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
                    let mut counts = crate::loading::ScanCounts::default();
                    let mut denied = None;
                    let mut preview_failure = None;
                    let mut next = Instant::now();
                    let mut on_event = |event: ScanEvent<'_>| -> ControlFlow<()> {
                        if cancelled.load(Ordering::Acquire) {
                            return ControlFlow::Break(());
                        }
                        if let Some(progress) = counts.observe(&event) {
                            state.progress = progress;
                        }
                        match &event {
                            ScanEvent::Fallback => {
                                state.provider = None;
                                match crate::index::preview::PreviewIndex::new(root.clone()) {
                                    Ok(next) => builder = next,
                                    Err(error) => {
                                        preview_failure = Some(error.to_string());
                                        return ControlFlow::Break(());
                                    }
                                }
                                state.snapshot = Some(placeholder.clone());
                                state.paged_ready = None;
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
                                    opened: None,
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
                    };
                    enum Prepared {
                        Staged(Box<Result<crate::scan::StagedScan, crate::index::Error>>),
                        Update(Result<crate::index::Update, crate::index::Error>),
                    }
                    let prepared = if may_reuse_preview {
                        Prepared::Staged(Box::new(index.scan_staged(&root, &[], usize::MAX, false, &mut on_event)))
                    } else {
                        Prepared::Update(index.scan_with_method_cancellable(&root, ntfs_mft, || cancelled.load(Ordering::Acquire), &mut on_event))
                    };
                    drop(on_event);
                    if let Some(error) = denied {
                        return Err(error.into());
                    }
                    if let Some(error) = preview_failure {
                        return Err(error.into());
                    }
                    let mut final_index = index.clone();
                    let update = match prepared {
                        Prepared::Update(update) => update?,
                        Prepared::Staged(staged) => {
                            let staged = (*staged)?;
                            if reusable_local_stage(&staged, &cancelled)? {
                                builder.flush()?;
                                final_index = builder.private_index();
                                final_database = builder.database();
                                final_owner = Some(builder.owner());
                            }
                            final_index.prepare_private_staged_root(&root, staged, || cancelled.load(Ordering::Acquire))?
                        }
                    };
                    if cancelled.load(Ordering::Acquire) {
                        return Err("refresh cancelled".into());
                    }
                    final_index.commit_revision_cancellable(&[update], Arc::clone(&cancelled))?;
                    let snapshot_limit = if state.paged_ready.is_some() { 0 } else { crate::index::MAX_SNAPSHOT_ENTRIES };
                    let finished = finish_local_refresh(&final_index, &final_database, &root, snapshot_limit, || cancelled.load(Ordering::Acquire))?;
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
                        ready.database_owner = final_owner.clone();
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
                    match Self::start_index(root, final_database) {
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
        Ok(Self {
            view,
            stop,
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
        })
    }

    /// Load and follow a locally readable committed index without the API.
    pub fn start_index(root: PathBuf, database: PathBuf) -> io::Result<Self> {
        Self::start_index_with_limit(root, database, crate::index::MAX_SNAPSHOT_ENTRIES)
    }

    pub(super) fn start_index_with_limit(
        root: PathBuf,
        database: PathBuf,
        snapshot_limit: u32,
    ) -> io::Result<Self> {
        Self::start_index_with_limits(
            root,
            database,
            snapshot_limit,
            crate::index::MAX_SNAPSHOT_ENTRIES as usize,
        )
    }

    fn start_index_with_limits(
        root: PathBuf,
        database: PathBuf,
        snapshot_limit: u32,
        preview_limit: usize,
    ) -> io::Result<Self> {
        let tracker = Arc::new(LoadingTracker::new(LoadingKind::LocalIndex));
        let initial = LocalScanView {
            snapshot: None,
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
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
                            if let Ok(Some(ready)) =
                                paged_existing_index(&root, &database, snapshot_limit)
                            {
                                updates.send_modify(|state| {
                                    state.active = false;
                                    state.problem = None;
                                    state.paged_ready = Some(ready);
                                });
                                break;
                            }
                            let mut source = crate::index::source::LocalIndexSource {
                                database: database.clone(),
                                requested: root.clone(),
                            };
                            let result = source.load_cancellable_with_preview_limit(
                                tracker.as_ref(),
                                &|| cancelled.load(Ordering::Acquire),
                                &mut |snapshot| {
                                    updates.send_modify(|state| {
                                        state.snapshot = Some(Arc::new(snapshot));
                                        state.progress = tracker.progress();
                                    });
                                    ControlFlow::Continue(())
                                },
                                preview_limit,
                            );
                            if cancelled.load(Ordering::Acquire) {
                                break;
                            }
                            let limited = result.as_ref().err().is_some_and(|error| {
                                matches!(
                                    error.downcast_ref::<crate::index::Error>(),
                                    Some(crate::index::Error::LimitExceeded { .. })
                                ) || error.downcast_ref::<io::Error>().is_some_and(|error| {
                                    error.get_ref().is_some_and(|cause| {
                                        cause.is::<crate::scan::preview::IndexPreviewLimit>()
                                    })
                                })
                            });
                            if limited
                                && let Ok(Some(ready)) = paged_existing_index(&root, &database, 0)
                            {
                                updates.send_modify(|state| {
                                    state.active = false;
                                    state.problem = None;
                                    state.paged_ready = Some(ready);
                                });
                                break;
                            }
                            let loaded = result.is_ok();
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
                            if loaded {
                                last = Some(revision);
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            last = None;
                            updates.send_modify(|state| {
                                state.active = false;
                                state.problem = Some(error.to_string());
                            });
                        }
                    }
                    thread::sleep(PREVIEW_INTERVAL);
                }
            })?;
        Ok(Self {
            view,
            stop,
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
        })
    }
}
impl Drop for LocalScanFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn direct_publication_stops_when_invalidation_arrives_during_verification() {
        use super::*;
        let invalid = Arc::new(AtomicBool::new(false));
        let cancelled = AtomicBool::new(false);
        let signal = invalid.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            signal.store(true, Ordering::Release);
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            verify_direct_publication(std::future::pending(), &invalid, &cancelled),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(DirectFeedError::Retry(_))));
        task.await.unwrap();
        invalid.store(false, Ordering::Release);
        cancelled.store(true, Ordering::Release);
        assert!(matches!(
            verify_direct_publication(std::future::pending(), &invalid, &cancelled).await,
            Ok(false)
        ));
    }

    #[test]
    fn direct_follow_batches_wait_for_publication_and_are_bounded() {
        use super::*;
        use crate::api::direct_mft::{LinkIdentity, ObservedLink};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let path = root.join("file");
        let entry = |size| {
            ObservedLink {
                id: 2,
                parent_id: 1,
                link: LinkIdentity {
                    parent: 1,
                    reference: 2,
                    name: "file".into(),
                },
                observation: crate::scan::Observation {
                    path: path.clone(),
                    kind: EntryKind::File,
                    object: Some(crate::snapshot::ObjectId {
                        volume: 1,
                        file: 42,
                    }),
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(size),
                        allocated: Bytes::Known(size),
                    },
                    observed_at: SystemTime::now(),
                    modified_at: None,
                    created_at: None,
                },
            }
            .into_provisional_indexed()
        };
        let mut preview =
            crate::api::direct_preview::DirectPreview::new(root.clone(), root.clone()).unwrap();
        preview.ingest(&[entry(0)], &[]).unwrap();
        preview.publish().unwrap();
        let mut pending = PendingDirectFollow::default();
        for size in 1..=120 {
            pending.push(vec![entry(size)], Vec::new()).unwrap();
        }
        let before = crate::index::Index::read_existing(preview.database()).unwrap();
        assert_eq!(
            before
                .by_path(&root, &path)
                .unwrap()
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            Bytes::Known(0)
        );
        drop(before);
        assert!(pending.apply(&mut preview).unwrap());
        preview.publish().unwrap();
        let after = crate::index::Index::read_existing(preview.database()).unwrap();
        assert_eq!(
            after
                .by_path(&root, &path)
                .unwrap()
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            Bytes::Known(120)
        );
        assert_eq!(preview.files(), 1);
        let progress = preview.pinned().unwrap().unwrap();
        assert_eq!((progress.files_found, progress.files_sized), (1, 1));
        assert!(!pending.apply(&mut preview).unwrap());
        let too_many = vec![entry(1); crate::api::direct_live::MAX_BATCH_ITEMS + 1];
        assert!(matches!(
            pending.push(too_many, Vec::new()),
            Err(crate::api::Error::DirectResnapshot)
        ));
        assert!(pending.batches.is_empty());

        use crate::api::direct_snapshot::DirectReadObserver;
        let observer = ExistingDirectPreview::default();
        observer
            .begin(&crate::api::DirectDirectoryHandle {
                root: root.clone(),
                path: root.clone(),
                instance: "test".into(),
                id: EntryId(1),
                continuity: crate::api::direct_mft::DirectContinuity::Observed,
            })
            .unwrap();
        observer.page(&[entry(0)]).unwrap();
        let (_, _, before) = observer.publish().unwrap().unwrap();
        let cached = observer.state.lock().unwrap().pinned.clone().unwrap();
        observer.publish().unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &cached,
            observer.state.lock().unwrap().pinned.as_ref().unwrap()
        ));
        drop(cached);
        pending.push(vec![entry(1)], Vec::new()).unwrap();
        pending.push(vec![entry(2)], Vec::new()).unwrap();
        assert!(observer.follow(&mut pending).unwrap());
        assert!(observer.state.lock().unwrap().pinned.is_none());
        let (_, _, after) = observer.publish().unwrap().unwrap();
        assert_eq!(
            before
                .directory(None, None, None, 8)
                .unwrap()
                .unwrap()
                .children[0]
                .entry
                .observed_bytes
                .apparent,
            Bytes::Known(0)
        );
        assert_eq!(
            after
                .directory(None, None, None, 8)
                .unwrap()
                .unwrap()
                .children[0]
                .entry
                .observed_bytes
                .apparent,
            Bytes::Known(2)
        );
        let root_entry = after
            .directory(None, None, None, 8)
            .unwrap()
            .unwrap()
            .directory
            .entry;
        let matching = crate::api::direct_mft::DirectoryProgress {
            id: EntryId(1),
            descendants: root_entry.descendants,
            subtree_bytes: root_entry.subtree_bytes,
        };
        pending.push(vec![entry(2)], vec![matching]).unwrap();
        assert!(observer.follow(&mut pending).unwrap());
        pending
            .push(
                Vec::new(),
                vec![crate::api::direct_mft::DirectoryProgress {
                    id: EntryId(1),
                    descendants: Counts::default(),
                    subtree_bytes: ByteSizes {
                        apparent: Bytes::Partial(3),
                        allocated: Bytes::Partial(3),
                    },
                }],
            )
            .unwrap();
        assert!(matches!(
            observer.follow(&mut pending),
            Err(crate::api::Error::DirectResnapshot)
        ));
        let mut replaced = entry(3);
        replaced.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 999,
        });
        pending.push(vec![replaced], Vec::new()).unwrap();
        assert!(matches!(
            observer.follow(&mut pending),
            Err(crate::api::Error::DirectResnapshot)
        ));
    }

    #[test]
    fn retained_direct_view_is_stale_without_mutating_or_recopying_the_original() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let original = LocalScanFeed::placeholder(temp.path()).unwrap();
        let stale = retained_stale_view(Some(&original), &original);
        assert!(!original.root().stale);
        assert!(stale.entries().all(|entry| entry.stale));
        assert_eq!(stale.root().path, original.root().path);
        assert!(Arc::ptr_eq(
            &stale,
            &retained_stale_view(Some(&stale), &original)
        ));
    }

    #[tokio::test]
    async fn direct_live_batches_120hz_without_overflow_or_losing_latest_update() {
        use super::*;
        use crate::api::{
            Error,
            direct_live::DirectLiveEvent,
            direct_mft::{LinkIdentity, ObservedLink},
        };
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        let item = ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "file".into(),
            },
            observation: crate::scan::Observation {
                path,
                kind: EntryKind::File,
                object: Some(crate::snapshot::ObjectId {
                    volume: 1,
                    file: 42,
                }),
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(0),
                    allocated: Bytes::Known(0),
                },
                observed_at: SystemTime::now(),
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let instance = "a".repeat(32);
        let server_instance = instance.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            let ready = serde_json::json!({"type":"ready", "instance":server_instance,
                "resnapshot":true, "provisional":true, "continuity":"observed"});
            socket
                .send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            let mut item = item;
            for sequence in 1..=120 {
                tokio::time::sleep(Duration::from_millis(8)).await;
                item.entry.observed_bytes.apparent = Bytes::Known(sequence);
                item.entry.subtree_bytes.apparent = Bytes::Partial(sequence);
                let event = DirectLiveEvent::Batch {
                    sequence,
                    entries: vec![item.clone()],
                    directories: Vec::new(),
                };
                let frame = serde_json::json!({"instance":server_instance, "event":event});
                socket
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }
            let frame = serde_json::json!({"instance":server_instance, "event":DirectLiveEvent::Finished { sequence: 120 }});
            socket
                .send(Message::Text(frame.to_string().into()))
                .await
                .unwrap();
            socket.close(None).await.unwrap();
        });
        let client = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let subscription = client
            .subscribe_direct_mft(temp.path(), &instance)
            .await
            .unwrap();
        let events = futures_util::stream::unfold(Some(subscription), |subscription| async move {
            let mut subscription = subscription?;
            let result = subscription.recv().await;
            let next = if result.is_ok() {
                Some(subscription)
            } else {
                None
            };
            Some((result, next))
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let invalid = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(forward_direct_live(events, sender, invalid.clone()));
        let root = temp.path().to_owned();
        let handle = crate::api::DirectDirectoryHandle {
            root: root.clone(),
            path: root,
            instance: "a".repeat(32),
            id: EntryId(1),
            continuity: crate::api::direct_mft::DirectContinuity::Observed,
        };
        let client = crate::api::Client::new("http://127.0.0.1:8118", None, None).unwrap();
        let mut source =
            crate::api::source::DirectMftPageSource::new_bounded(client, handle, 4, 10, 1_000_000)
                .unwrap();
        let mut batches = 0;
        let mut latest = None;
        let mut last_publication: Option<tokio::time::Instant> = None;
        let mut finished = false;
        while let Some(event) = receiver.recv().await {
            match event {
                Ok(ForwardedDirectEvent::Batches(pending)) => {
                    batches += 1;
                    let snapshot = source
                        .apply_live_ordered(pending.batches)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(snapshot.root().descendants.files, 1);
                    let Some(Bytes::Partial(bytes)) = Some(snapshot.root().subtree_bytes.apparent)
                    else {
                        panic!("missing file size")
                    };
                    latest = Some(Bytes::Known(bytes));
                    use crate::map::{
                        CellRect, Glyphs, LayoutRequest, MapLayout, TerminalFrame, TerminalMetrics,
                        TerminalText, TerminalViewport,
                    };
                    let metrics = TerminalMetrics::default();
                    let clip = CellRect {
                        left: 0,
                        top: 0,
                        right: 80,
                        bottom: 24,
                    };
                    let layout = metrics
                        .treemap()
                        .layout(
                            &snapshot,
                            LayoutRequest {
                                root: snapshot.root().id,
                                metric: crate::snapshot::ByteMetric::Apparent,
                                bounds: metrics.bounds(80, 24),
                            },
                        )
                        .unwrap();
                    assert!(
                        layout
                            .tiles
                            .iter()
                            .any(|tile| tile.id == crate::map::TileId::Entry(EntryId(2))
                                && tile.weight == Bytes::Partial(bytes))
                    );
                    let frame =
                        TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
                    let text = TerminalText {
                        glyphs: Glyphs::Ascii,
                    }
                    .render(
                        &snapshot,
                        &layout,
                        &frame,
                        clip,
                        crate::snapshot::ByteMetric::Apparent,
                    );
                    assert!(text.contains("file"));
                    let now = tokio::time::Instant::now();
                    if let Some(previous) = last_publication {
                        assert!(now.duration_since(previous) >= Duration::from_millis(450));
                    }
                    last_publication = Some(now);
                }
                Ok(ForwardedDirectEvent::Finished) => finished = true,
                Err(Error::Disconnected) => break,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        task.await.unwrap();
        server.await.unwrap();
        assert!(!invalid.load(Ordering::Acquire));
        assert!(finished);
        assert!(batches < 120, "events were not coalesced");
        assert_eq!(latest, Some(Bytes::Known(120)));
    }

    #[tokio::test]
    async fn direct_live_finish_and_disconnect_do_not_bypass_batch_interval() {
        use crate::api::{Error, direct_live::DirectLiveEvent};
        let events = futures_util::stream::unfold(0_u8, |step| async move {
            if step == 1 {
                tokio::time::sleep(Duration::from_millis(550)).await;
            }
            let event = match step {
                0 | 1 | 3 => Ok(DirectLiveEvent::Batch {
                    sequence: u64::from(step) + 1,
                    entries: Vec::new(),
                    directories: vec![crate::api::direct_mft::DirectoryProgress {
                        id: EntryId(u64::from(step) + 1),
                        descendants: Counts::default(),
                        subtree_bytes: ByteSizes {
                            apparent: Bytes::Partial(0),
                            allocated: Bytes::Partial(0),
                        },
                    }],
                }),
                2 => Ok(DirectLiveEvent::Finished { sequence: 2 }),
                4 => Err(Error::Disconnected),
                _ => return None,
            };
            Some((event, step + 1))
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let invalid = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(forward_direct_live(events, sender, invalid.clone()));
        let mut order = Vec::new();
        let mut last = None;
        while let Some(event) = receiver.recv().await {
            match event {
                Ok(ForwardedDirectEvent::Batches(batch)) => {
                    let now = tokio::time::Instant::now();
                    if let Some(previous) = last {
                        assert!(now.duration_since(previous) >= Duration::from_millis(450));
                    }
                    last = Some(now);
                    assert_eq!(batch.directories, 1);
                    order.push("batch");
                }
                Ok(ForwardedDirectEvent::Finished) => order.push("finished"),
                Err(Error::Disconnected) => {
                    order.push("disconnected");
                    break;
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        task.await.unwrap();
        assert!(!invalid.load(Ordering::Acquire));
        assert_eq!(
            order,
            ["batch", "batch", "finished", "batch", "disconnected"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_live_drains_when_input_is_continuously_ready() {
        use super::*;
        use crate::api::{Error, direct_live::DirectLiveEvent};

        // Every poll is ready, including after the timer is due. The short
        // delay lets the timer expire before the bounded directory queue fills.
        let events = futures_util::stream::unfold(0_u64, |sequence| async move {
            let event = if sequence < 600 {
                std::thread::sleep(Duration::from_millis(2));
                Ok(DirectLiveEvent::Batch {
                    sequence,
                    entries: Vec::new(),
                    directories: vec![crate::api::direct_mft::DirectoryProgress {
                        id: EntryId(1),
                        descendants: Counts::default(),
                        subtree_bytes: ByteSizes {
                            apparent: Bytes::Partial(0),
                            allocated: Bytes::Partial(0),
                        },
                    }],
                })
            } else if sequence == 600 {
                Ok(DirectLiveEvent::Finished { sequence })
            } else if sequence == 601 {
                Err(Error::Disconnected)
            } else {
                return None;
            };
            Some((event, sequence + 1))
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let invalid = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(forward_direct_live(events, sender, invalid.clone()));
        let mut count = 0;
        while let Some(event) = receiver.recv().await {
            match event {
                Ok(ForwardedDirectEvent::Batches(pending)) => count += pending.directories,
                Ok(ForwardedDirectEvent::Finished) => {}
                Err(Error::Disconnected) => break,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        task.await.unwrap();
        assert!(!invalid.load(Ordering::Acquire));
        assert_eq!(count, 600);
    }

    #[tokio::test]
    async fn direct_live_errors_and_overflow_bypass_a_full_queue() {
        use super::*;
        use crate::api::{Error, direct_live::DirectLiveEvent};

        let batch = || DirectLiveEvent::Batch {
            sequence: 1,
            entries: Vec::new(),
            directories: vec![crate::api::direct_mft::DirectoryProgress {
                id: EntryId(1),
                descendants: Counts::default(),
                subtree_bytes: ByteSizes {
                    apparent: Bytes::Partial(0),
                    allocated: Bytes::Partial(0),
                },
            }],
        };
        for (events, fill) in [
            (vec![Ok(batch()), Err(Error::DirectResnapshot)], false),
            (
                vec![
                    Ok(batch()),
                    Ok(DirectLiveEvent::Invalidated { sequence: 2 }),
                ],
                false,
            ),
            (
                vec![
                    Ok(batch()),
                    Ok(DirectLiveEvent::Finished { sequence: 1 }),
                    Ok(DirectLiveEvent::Invalidated { sequence: 1 }),
                ],
                false,
            ),
            (
                vec![Ok(batch()), Ok(DirectLiveEvent::Finished { sequence: 2 })],
                true,
            ),
        ] {
            let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
            if fill {
                sender.try_send(Ok(ForwardedDirectEvent::Finished)).unwrap();
            }
            let invalid = Arc::new(AtomicBool::new(false));
            tokio::time::timeout(
                Duration::from_secs(1),
                forward_direct_live(futures_util::stream::iter(events), sender, invalid.clone()),
            )
            .await
            .unwrap();
            assert!(invalid.load(Ordering::Acquire));
            if !fill {
                assert!(matches!(
                    receiver.try_recv(),
                    Ok(Err(Error::DirectResnapshot))
                ));
                assert!(receiver.try_recv().is_err());
            }
        }

        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        let invalid = Arc::new(AtomicBool::new(false));
        forward_direct_live(
            futures_util::stream::iter([
                Ok(DirectLiveEvent::Finished { sequence: 0 }),
                Err(Error::Disconnected),
            ]),
            sender,
            invalid.clone(),
        )
        .await;
        assert!(!invalid.load(Ordering::Acquire));
        assert!(matches!(
            receiver.recv().await,
            Some(Ok(ForwardedDirectEvent::Finished))
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(Err(Error::Disconnected))
        ));
    }
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_refresh_previews_only_new_stream_and_recovers_after_invalidation() {
        use crate::api::{
            self,
            direct_mft::{DirectQuery, DirectoryProgress, LinkIdentity, ObservedLink, QueryPage},
            direct_supervisor::{DirectSupervisor, DirectSupervisorStatus},
        };
        use std::sync::atomic::AtomicUsize;
        struct NoRoots;
        impl api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &std::path::Path) -> api::RefreshReply {
                api::RefreshReply::Busy
            }
        }
        struct FreshSource {
            root: PathBuf,
            generation: usize,
            sent: bool,
            finish: bool,
            invalid: Arc<AtomicBool>,
            follow: Arc<AtomicBool>,
        }
        impl DirectQuery for FreshSource {
            fn verify(&self) -> io::Result<()> {
                if self.generation > 0 && self.invalid.load(Ordering::Acquire) {
                    Err(io::Error::other("generation invalidated"))
                } else {
                    Ok(())
                }
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if self.sent {
                    if self.invalid.load(Ordering::Acquire) {
                        return Err(io::Error::other("generation invalidated"));
                    }
                    if self.finish {
                        return Ok(None);
                    }
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                self.sent = true;
                let name = match self.generation {
                    0 => "old",
                    1 => "fresh",
                    _ => "newer",
                };
                Ok(Some(vec![
                    ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: name.into(),
                        },
                        observation: crate::scan::Observation {
                            path: self.root.join(name),
                            kind: EntryKind::File,
                            object: Some(crate::snapshot::ObjectId {
                                volume: 1,
                                file: 42,
                            }),
                            links: Some(1),
                            bytes: ByteSizes {
                                apparent: Bytes::Known(3),
                                allocated: Bytes::Known(4),
                            },
                            observed_at: SystemTime::now(),
                            modified_at: None,
                            created_at: None,
                        },
                    }
                    .into_provisional_indexed(),
                ]))
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn follow_next(
                &mut self,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if !self.follow.swap(false, Ordering::AcqRel) {
                    return Ok(None);
                }
                Ok(Some(vec![
                    ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: "fresh".into(),
                        },
                        observation: crate::scan::Observation {
                            path: self.root.join("fresh"),
                            kind: EntryKind::File,
                            object: Some(crate::snapshot::ObjectId {
                                volume: 1,
                                file: 42,
                            }),
                            links: Some(1),
                            bytes: ByteSizes {
                                apparent: Bytes::Known(25),
                                allocated: Bytes::Known(28),
                            },
                            observed_at: SystemTime::now(),
                            modified_at: None,
                            created_at: None,
                        },
                    }
                    .into_provisional_indexed(),
                ]))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let old = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[old]).unwrap();
        std::fs::remove_file(root.join("old")).unwrap();
        let api = api::Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let generations = Arc::new(AtomicUsize::new(0));
        let invalid = Arc::new(AtomicBool::new(false));
        let follow = Arc::new(AtomicBool::new(false));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let root = root.clone();
            let generations = generations.clone();
            let invalid = invalid.clone();
            let follow = follow.clone();
            move || {
                let generation = generations.fetch_add(1, Ordering::AcqRel);
                let root = root.clone();
                let invalid = invalid.clone();
                let follow = follow.clone();
                let (sender, worker) = api::direct_mft::spawn_direct_worker(2, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut FreshSource {
                            root,
                            generation,
                            sent: false,
                            finish: false,
                            invalid,
                            follow,
                        },
                        requests,
                    );
                    Ok(())
                })?;
                sender.mark_test_observed();
                Ok((sender, worker))
            }
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    *status.borrow_and_update(),
                    DirectSupervisorStatus::Ready { .. }
                ) {
                    break;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let feed =
            LocalScanFeed::start_direct_refresh(api::Client::in_process(api.clone()), root.clone())
                .unwrap();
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
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow().clone();
                assert!(state.problem.is_none(), "{:?}", state.problem);
                if let Some(ready) = state.paged_ready {
                    assert_eq!(state.progress.kind, LoadingKind::Files);
                    assert_eq!(state.progress.completed, 1);
                    assert_eq!(state.progress.total, None);
                    break ready;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let read = crate::index::Index::read_existing(&ready.database).unwrap();
        let fresh = read.by_path(&root, &root.join("fresh")).unwrap().unwrap();
        assert_eq!(fresh.entry.coverage, Coverage::Partial);
        assert!(read.by_path(&root, &root.join("old")).unwrap().is_none());
        drop(read);
        invalid.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow().clone();
                if state.active && state.problem.is_some() {
                    assert!(state.paged_ready.is_none());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        invalid.store(false, Ordering::Release);
        let recovered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow().clone();
                if let Some(next) = state.paged_ready {
                    break next;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_ne!(ready.database, recovered.database);
        let read = crate::index::Index::read_existing(&recovered.database).unwrap();
        assert!(read.by_path(&root, &root.join("newer")).unwrap().is_some());
        assert!(read.by_path(&root, &root.join("fresh")).unwrap().is_none());
        drop(read);
        drop(feed);
        supervisor.shutdown().await;
        invalid.store(false, Ordering::Release);
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let root = root.clone();
            let invalid = invalid.clone();
            let follow = follow.clone();
            move || {
                let root = root.clone();
                let invalid = invalid.clone();
                let follow = follow.clone();
                let (sender, worker) = api::direct_mft::spawn_direct_worker(2, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut FreshSource {
                            root,
                            generation: 1,
                            sent: false,
                            finish: true,
                            invalid,
                            follow,
                        },
                        requests,
                    );
                    Ok(())
                })?;
                sender.mark_test_observed();
                Ok((sender, worker))
            }
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    *status.borrow_and_update(),
                    DirectSupervisorStatus::Ready { .. }
                ) {
                    break;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let tracker = LoadingTracker::new(LoadingKind::RemoteIndex);
        let mut frames = Vec::new();
        let snapshot = api::load_fresh_direct_with_preview(
            &api::Client::in_process(api.clone()),
            &root,
            &tracker,
            &mut |frame| {
                frames.push(frame);
                ControlFlow::Continue(())
            },
        )
        .await
        .unwrap();
        assert!(
            frames
                .iter()
                .flatten()
                .any(|frame| frame.entries().any(|entry| entry.path.ends_with("fresh")))
        );
        assert!(
            frames
                .iter()
                .flatten()
                .all(|frame| !frame.entries().any(|entry| entry.path.ends_with("old")))
        );
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path.ends_with("fresh"))
        );
        assert!(!snapshot.entries().any(|entry| entry.path.ends_with("old")));
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message.contains("provisional"))
        );
        let mut publications = Vec::new();
        let fresh = api::stream_fresh_direct_pages(
            &api::Client::in_process(api.clone()),
            &root,
            &tracker,
            &mut |publication| {
                publications.push(publication);
                ControlFlow::Continue(())
            },
        )
        .await
        .unwrap();
        use crate::query::Backend;
        let backend = crate::query::Preview(fresh.handle);
        let page = backend
            .page(
                &crate::query::Query {
                    view: crate::query::View::List,
                    text: Default::default(),
                    scope: Some(root.clone()),
                    metric: crate::snapshot::ByteMetric::Apparent,
                    filters: Default::default(),
                },
                50,
                None,
                &|| false,
            )
            .unwrap();
        assert!(
            page.hits
                .iter()
                .any(|hit| hit.indexed.entry.path.ends_with("fresh"))
        );
        assert!(
            !page
                .hits
                .iter()
                .any(|hit| hit.indexed.entry.path.ends_with("old"))
        );
        assert!(publications.iter().all(Option::is_some));
        let mut saw_initial = false;
        let mut saw_update = false;
        let mut saw_invalidation = false;
        let result =
            tokio::time::timeout(
                Duration::from_secs(10),
                api::follow_fresh_direct_pages(
                    &api::Client::in_process(api.clone()),
                    &root,
                    &tracker,
                    &mut |publication| {
                        let Some(publication) = publication else {
                            saw_invalidation = true;
                            return ControlFlow::Continue(());
                        };
                        if publication.finished && !saw_initial {
                            saw_initial = true;
                            follow.store(true, Ordering::Release);
                        }
                        let backend = crate::query::Preview(publication.handle);
                        let page = backend
                            .page(
                                &crate::query::Query {
                                    view: crate::query::View::List,
                                    text: Default::default(),
                                    scope: Some(root.clone()),
                                    metric: crate::snapshot::ByteMetric::Apparent,
                                    filters: Default::default(),
                                },
                                50,
                                None,
                                &|| false,
                            )
                            .unwrap();
                        if page.hits.iter().any(|hit| {
                            hit.indexed.entry.observed_bytes.apparent == Bytes::Known(25)
                        }) {
                            saw_update = true;
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                ),
            )
            .await
            .unwrap();
        assert!(matches!(result, Err(api::Error::Cancelled)));
        assert!(saw_initial && saw_update && saw_invalidation);
        let retained = index.read().unwrap();
        assert!(
            retained
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        assert!(
            retained
                .by_path(&root, &root.join("fresh"))
                .unwrap()
                .is_none()
        );
        drop(retained);
        let finished_feed =
            LocalScanFeed::start_direct_refresh(api::Client::in_process(api), root.clone())
                .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = finished_feed.view.borrow().clone();
                assert!(state.problem.is_none(), "{:?}", state.problem);
                if !state.active && state.following && state.paged_ready.is_some() {
                    assert_eq!(state.progress.completed, 1);
                    assert_eq!(state.progress.total, Some(1));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        follow.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = finished_feed.view.borrow().clone();
                assert!(state.problem.is_none(), "{:?}", state.problem);
                if let Some(ready) = state.paged_ready {
                    let read = crate::index::Index::read_existing(&ready.database).unwrap();
                    if read
                        .by_path(&root, &root.join("fresh"))
                        .unwrap()
                        .is_some_and(|entry| {
                            entry.entry.observed_bytes.apparent == Bytes::Known(25)
                        })
                    {
                        assert_eq!(state.progress.completed, 1);
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        invalid.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = finished_feed.view.borrow().clone();
                if state.problem.is_some() {
                    assert!(!state.following);
                    assert!(state.active);
                    assert!(state.paged_ready.is_none());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        invalid.store(false, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = finished_feed.view.borrow().clone();
                if !state.active && state.following && state.paged_ready.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(finished_feed);
        supervisor.shutdown().await;
    }

    #[test]
    fn retried_direct_read_clears_published_totals_without_waiting_for_a_batch() {
        use crate::api::{direct_mft::DirectContinuity, direct_snapshot::DirectReadObserver};
        let root = std::env::temp_dir();
        let handle = crate::api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let partial = super::super::direct_totals::DirectReadTotals::new(&handle);
        partial.begin(&handle).unwrap();
        let base = LocalScanFeed::placeholder(&root).unwrap();
        let mut entry = base.root().clone();
        entry.subtree_bytes.apparent = Bytes::Partial(42);
        let snapshot = Snapshot::new(
            entry.id,
            [entry],
            base.times(),
            base.attribution(),
            Vec::new(),
        )
        .unwrap();
        let (updates, view) = watch::channel(LocalScanView {
            snapshot: Some(Arc::new(snapshot)),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::LocalMftDirectory,
                completed: 1,
                total: None,
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        });
        let mut epoch = Some(partial.epoch());
        partial.invalidate();
        assert!(clear_restarted_partial(&partial, &mut epoch, true, &updates).unwrap());
        assert_eq!(
            view.borrow()
                .snapshot
                .as_ref()
                .unwrap()
                .root()
                .subtree_bytes
                .apparent,
            Bytes::Unknown
        );
        assert_eq!(view.borrow().progress.completed, 0);
        assert!(!clear_restarted_partial(&partial, &mut epoch, true, &updates).unwrap());
    }

    #[test]
    fn local_direct_unavailable_reports_how_to_use_service_without_refreshing() {
        use crate::api::{self, Refresh, RefreshReply};
        use std::sync::atomic::AtomicUsize;

        struct NoRefresh(Arc<AtomicUsize>);
        impl Refresh for NoRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &std::path::Path) -> RefreshReply {
                self.0.fetch_add(1, Ordering::AcqRel);
                RefreshReply::Busy
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let api = api::Api::new(index, Arc::new(NoRefresh(requests.clone()))).unwrap();
        let feed =
            LocalScanFeed::start_local_direct(api::Client::in_process(api.clone()), root).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = feed.view.borrow().clone();
            if !state.active {
                let problem = state
                    .problem
                    .expect("missing direct source must be reported");
                assert!(problem.contains("local MFT is unavailable"), "{problem}");
                assert!(problem.contains("--server HOST --indexed"), "{problem}");
                assert_eq!(state.progress.kind, LoadingKind::LocalMftRoot);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "local MFT failure did not settle"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(requests.load(Ordering::Acquire), 0);
        drop(feed);
    }

    #[test]
    fn direct_live_view_follows_walk_after_source_is_withdrawn() {
        use crate::api::{self, Refresh, RefreshReply};
        use std::sync::atomic::AtomicUsize;

        struct WalkRoot {
            root: PathBuf,
            requests: Arc<AtomicUsize>,
        }
        impl Refresh for WalkRoot {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &std::path::Path) -> RefreshReply {
                self.requests.fetch_add(1, Ordering::AcqRel);
                RefreshReply::Queued
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let scope = root.join("sub");
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(scope.join("file"), b"hello").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let scope = dunce::canonicalize(scope).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let api = api::Api::new(
            index.clone(),
            Arc::new(WalkRoot {
                root: root.clone(),
                requests: requests.clone(),
            }),
        )
        .unwrap();
        let walk_client = api::Client::in_process(api.clone());
        let resolved = resolve_walk_handoff(&walk_client, &root, &scope, &AtomicBool::new(false))
            .expect("the selected walk directory should resolve");
        assert_eq!(resolved.source.path, root);
        assert_eq!(resolved.directory.path, scope);
        assert!(
            resolve_walk_handoff(&walk_client, &scope, &scope, &AtomicBool::new(false)).is_err()
        );
        let placeholder = LocalScanFeed::placeholder(&scope).unwrap();
        let (updates, observed) = watch::channel(LocalScanView {
            snapshot: Some(placeholder.clone()),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::RemoteIndex,
                completed: 0,
                total: None,
            },
            active: true,
            following: true,
            problem: None,
            fallback_reason: None,
            provider: None,
        });
        let (live_updates, mut live_view) = watch::channel(super::super::live::LiveView::default());
        live_updates.send_modify(|view| view.snapshot_limit = true);
        follow_walk_updates(
            &walk_client,
            &root,
            &scope,
            &placeholder,
            &updates,
            &AtomicBool::new(false),
            &mut live_view,
        );
        let state = observed.borrow().clone();
        assert!(!state.active);
        assert!(state.problem.is_none());
        let follow = state
            .remote_follow
            .expect("oversized walk root should switch to pages");
        assert!(follow.client.is_some());
        assert_eq!(follow.root, root);
        assert_eq!(follow.directory, Some(resolved.directory.id));
        assert_eq!(follow.initial.unwrap().directory.path, scope);
        let paged = super::super::paged_live::PagedFeed::start_read_only(
            walk_client.clone(),
            crate::api::DirectoryRequest {
                root: root.clone(),
                directory: follow.directory,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            Some(root.clone()),
            PREVIEW_INTERVAL,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(frame) = &paged.view.borrow().frame {
                assert_eq!(frame.page.directory.entry.path, scope);
                assert!(
                    frame
                        .page
                        .children
                        .iter()
                        .any(|entry| entry.entry.path.ends_with("file"))
                );
                break;
            }
            assert!(Instant::now() < deadline, "paged walk handoff did not load");
            thread::sleep(Duration::from_millis(10));
        }
        drop(paged);
        let (direct, pending) = api::direct_mft::direct_request_channel(2).unwrap();
        let instance = api.attach_direct(root.clone(), direct).unwrap();
        let feed =
            LocalScanFeed::start_direct(api::Client::in_process(api.clone()), scope.clone(), true)
                .unwrap();
        // Wait until the client actually has a direct request in flight, then
        // withdraw that generation just as a failed candidate does.
        let request_deadline = Instant::now() + Duration::from_secs(5);
        let pending_request = loop {
            match pending.try_recv() {
                Ok(request) => break request,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < request_deadline,
                        "direct request was not sent"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("direct request channel failed: {error}"),
            }
        };
        assert!(api.detach_direct_instance(&root, &instance).unwrap());
        drop(pending_request);
        drop(pending);
        let existing =
            LocalScanFeed::start_direct(api::Client::in_process(api.clone()), scope.clone(), false)
                .unwrap();
        let existing_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = existing.view.borrow().clone();
            if !state.active {
                assert!(state.problem.is_some());
                assert_eq!(requests.load(Ordering::Acquire), 0);
                break;
            }
            assert!(
                Instant::now() < existing_deadline,
                "existing-only view did not stop"
            );
            thread::sleep(Duration::from_millis(10));
        }
        drop(existing);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = feed.view.borrow().clone();
            if state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.root().path == scope
                    && snapshot.entries().any(|entry| entry.path.ends_with("file"))
            }) {
                assert_eq!(state.progress.kind, LoadingKind::RemoteIndex);
                assert_eq!(requests.load(Ordering::Acquire), 0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "walk fallback did not load: {:?}",
                state.problem
            );
            thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(scope.join("new"), b"changed").unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = index.commit(&[update]).unwrap().unwrap();
        api.publish(&[commit]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = feed.view.borrow().clone();
            if state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.entries().any(|entry| entry.path.ends_with("new")))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "walk live update did not arrive: {:?}",
                state.problem
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn direct_feed_navigates_and_cancels_an_inflight_child_read() {
        use crate::api::{
            self,
            direct_mft::{DirectQuery, DirectoryProgress, LinkIdentity, ObservedLink, QueryPage},
        };
        use std::sync::atomic::AtomicUsize;
        struct NoRoots {
            root: PathBuf,
            walk_enabled: Arc<AtomicBool>,
        }
        impl api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                if self.walk_enabled.load(Ordering::Acquire) {
                    vec![self.root.clone()]
                } else {
                    Vec::new()
                }
            }
            fn request(&self, _: &std::path::Path) -> api::RefreshReply {
                unreachable!()
            }
        }
        struct Fake {
            root: PathBuf,
            block: Arc<AtomicBool>,
            slow: Arc<AtomicBool>,
            fail_later: Arc<AtomicBool>,
            linked: Arc<AtomicBool>,
            mutated: Arc<AtomicBool>,
            entered: Arc<AtomicBool>,
            root_calls: Arc<AtomicUsize>,
            scan_calls: Arc<AtomicUsize>,
            follow_size: Arc<AtomicUsize>,
            follow_summary: Arc<AtomicUsize>,
            valid: Arc<AtomicBool>,
            scanned: bool,
        }
        impl DirectQuery for Fake {
            fn verify(&self) -> io::Result<()> {
                if self.valid.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "checkpoint changed",
                    ))
                }
            }
            fn page(
                &mut self,
                id: u64,
                cursor: Option<&str>,
                _: usize,
                _: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                if id == 2 && self.block.load(Ordering::Acquire) {
                    self.entered.store(true, Ordering::Release);
                    while self.block.load(Ordering::Acquire) && cancelled().is_continue() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    if self.block.load(Ordering::Acquire) {
                        return Err(io::Error::from(io::ErrorKind::Interrupted));
                    }
                }
                if id == 1 {
                    self.root_calls.fetch_add(1, Ordering::AcqRel);
                }
                if id == 2
                    && self.slow.load(Ordering::Acquire)
                    && let Some(cursor) = cursor
                {
                    let number = u32::from_str_radix(cursor, 16).unwrap();
                    if number >= 16 && self.fail_later.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "injected page failure",
                        ));
                    }
                    let linked = self.linked.load(Ordering::Acquire);
                    let first = if linked { 1 } else { 16 };
                    let second = if linked { 2 } else { 32 };
                    let entries = match number {
                        number if number == first || number == second => {
                            let (id, size) = if number == first {
                                (4, 5)
                            } else {
                                (5, if linked { 5 } else { 7 })
                            };
                            let path = self.root.join("sub").join(format!("leaf{id}"));
                            vec![
                                ObservedLink {
                                    id,
                                    parent_id: 2,
                                    link: LinkIdentity {
                                        parent: 2,
                                        reference: id,
                                        name: path.file_name().unwrap().to_owned(),
                                    },
                                    observation: crate::scan::Observation {
                                        path,
                                        kind: EntryKind::File,
                                        object: Some(crate::snapshot::ObjectId {
                                            volume: 1,
                                            file: if linked { 4 } else { id.into() },
                                        }),
                                        links: Some(if linked { 2 } else { 1 }),
                                        bytes: ByteSizes {
                                            apparent: Bytes::Known(size),
                                            allocated: Bytes::Known(size),
                                        },
                                        observed_at: SystemTime::UNIX_EPOCH,
                                        modified_at: None,
                                        created_at: None,
                                    },
                                }
                                .into_provisional_indexed(),
                            ]
                        }
                        _ => Vec::new(),
                    };
                    return Ok(QueryPage {
                        entries,
                        next: (number < if linked { 2 } else { 48 })
                            .then(|| format!("{:048x}", number + 1)),
                    });
                }
                let (child_id, path, kind) = if id == 1 {
                    (2, self.root.join("sub"), EntryKind::Directory)
                } else {
                    (3, self.root.join("sub").join("leaf"), EntryKind::File)
                };
                let entry = ObservedLink {
                    id: child_id,
                    parent_id: id,
                    link: LinkIdentity {
                        parent: id,
                        reference: child_id,
                        name: path.file_name().unwrap().to_owned(),
                    },
                    observation: crate::scan::Observation {
                        path,
                        kind,
                        object: Some(crate::snapshot::ObjectId {
                            volume: 1,
                            file: child_id.into(),
                        }),
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(
                                if id == 2 && self.mutated.load(Ordering::Acquire) {
                                    9
                                } else {
                                    3
                                },
                            ),
                            allocated: Bytes::Known(4),
                        },
                        observed_at: SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    },
                }
                .into_provisional_indexed();
                Ok(QueryPage {
                    entries: vec![entry],
                    next: (id == 2 && self.slow.load(Ordering::Acquire))
                        .then(|| format!("{:048x}", 1)),
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                self.scan_calls.fetch_add(1, Ordering::AcqRel);
                if self.scanned {
                    return Ok(None);
                }
                self.scanned = true;
                Ok(Some(vec![
                    ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: "sub".into(),
                        },
                        observation: crate::scan::Observation {
                            path: self.root.join("sub"),
                            kind: EntryKind::Directory,
                            object: Some(crate::snapshot::ObjectId { volume: 1, file: 2 }),
                            links: Some(1),
                            bytes: ByteSizes {
                                apparent: Bytes::Known(3),
                                allocated: Bytes::Known(4),
                            },
                            observed_at: SystemTime::UNIX_EPOCH,
                            modified_at: None,
                            created_at: None,
                        },
                    }
                    .into_provisional_indexed(),
                ]))
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
            fn follow_next(
                &mut self,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                let size = self.follow_size.swap(0, Ordering::AcqRel);
                if size == 0 {
                    return Ok(None);
                }
                self.follow_summary.store(size, Ordering::Release);
                let path = self.root.join("sub").join("leaf");
                Ok(Some(vec![
                    ObservedLink {
                        id: 3,
                        parent_id: 2,
                        link: LinkIdentity {
                            parent: 2,
                            reference: 3,
                            name: "leaf".into(),
                        },
                        observation: crate::scan::Observation {
                            path,
                            kind: EntryKind::File,
                            object: Some(crate::snapshot::ObjectId { volume: 1, file: 3 }),
                            links: Some(1),
                            bytes: ByteSizes {
                                apparent: Bytes::Known(size as u64),
                                allocated: Bytes::Known(size as u64),
                            },
                            observed_at: SystemTime::UNIX_EPOCH,
                            modified_at: None,
                            created_at: None,
                        },
                    }
                    .into_provisional_indexed(),
                ]))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                let size = self.follow_summary.swap(0, Ordering::AcqRel);
                if size == 0 {
                    return Ok(Vec::new());
                }
                Ok(vec![DirectoryProgress {
                    id: EntryId(2),
                    descendants: Counts {
                        files: 1,
                        directories: 0,
                    },
                    subtree_bytes: ByteSizes {
                        apparent: Bytes::Partial(size as u64),
                        allocated: Bytes::Partial(size as u64),
                    },
                }])
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/leaf"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let walk_enabled = Arc::new(AtomicBool::new(false));
        let api = api::Api::new(
            index,
            Arc::new(NoRoots {
                root: root.clone(),
                walk_enabled: walk_enabled.clone(),
            }),
        )
        .unwrap();
        let block = Arc::new(AtomicBool::new(false));
        let slow = Arc::new(AtomicBool::new(false));
        let fail_later = Arc::new(AtomicBool::new(false));
        let linked = Arc::new(AtomicBool::new(false));
        let mutated = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let root_calls = Arc::new(AtomicUsize::new(0));
        let scan_calls = Arc::new(AtomicUsize::new(0));
        let follow_size = Arc::new(AtomicUsize::new(0));
        let follow_summary = Arc::new(AtomicUsize::new(0));
        let valid = Arc::new(AtomicBool::new(true));
        let worker_root = root.clone();
        let worker_block = block.clone();
        let worker_slow = slow.clone();
        let worker_fail_later = fail_later.clone();
        let worker_linked = linked.clone();
        let worker_mutated = mutated.clone();
        let worker_entered = entered.clone();
        let worker_calls = root_calls.clone();
        let worker_scan_calls = scan_calls.clone();
        let worker_follow_size = follow_size.clone();
        let worker_follow_summary = follow_summary.clone();
        let worker_valid = valid.clone();
        let (sender, worker) = api::direct_mft::spawn_direct_worker(2, move |requests| {
            api::direct_mft::serve_direct_requests(
                &mut Fake {
                    root: worker_root,
                    block: worker_block,
                    slow: worker_slow,
                    fail_later: worker_fail_later,
                    linked: worker_linked,
                    mutated: worker_mutated,
                    entered: worker_entered,
                    root_calls: worker_calls,
                    scan_calls: worker_scan_calls,
                    follow_size: worker_follow_size,
                    follow_summary: worker_follow_summary,
                    valid: worker_valid,
                    scanned: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let existing =
            LocalScanFeed::start_direct(api::Client::in_process(api.clone()), root.clone(), false)
                .unwrap();
        let existing_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = existing.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && state
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.entry(EntryId(2)).is_some())
            {
                break;
            }
            assert!(
                Instant::now() < existing_deadline,
                "existing direct view did not load"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        let local_stage = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let visitor_client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(local_stage.path().to_owned());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime
            .block_on(visitor_client.resolve_direct_mft_directory(&root, 100))
            .unwrap()
            .unwrap();
        let visitor = super::super::direct_totals::DirectReadTotals::new(&handle);
        let tracker = LoadingTracker::new(LoadingKind::LocalMftDirectory);
        runtime
            .block_on(crate::api::direct_snapshot::visit_existing_observed(
                &visitor_client,
                &root,
                &tracker,
                &visitor,
            ))
            .unwrap();
        let existing_page = existing.view.borrow().snapshot.clone().unwrap();
        let (visited, _) = visitor.project(&existing_page).unwrap();
        assert_eq!(visited.root().subtree_bytes.apparent, Bytes::Partial(3));
        assert_eq!(
            visited.entry(EntryId(2)).unwrap().subtree_bytes.apparent,
            Bytes::Partial(3)
        );
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        assert!(
            std::fs::read_dir(local_stage.path())
                .unwrap()
                .next()
                .is_none()
        );
        let paged =
            LocalScanFeed::start_local_direct_paged(visitor_client.clone(), root.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = paged.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active && paged.has_remote_page() {
                let snapshot = state.snapshot.unwrap();
                assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(3));
                assert_ne!(snapshot.root().coverage, Coverage::Complete);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "paged existing MFT view did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let mut idle = paged.view.clone();
        idle.borrow_and_update();
        thread::sleep(Duration::from_millis(1100));
        assert!(
            !idle.has_changed().unwrap(),
            "idle direct pages should not be republished"
        );
        drop(paged);
        let scoped =
            LocalScanFeed::start_local_direct_paged(visitor_client.clone(), root.join("sub"))
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = scoped.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active && scoped.has_remote_page() {
                let snapshot = state.snapshot.unwrap();
                assert_eq!(snapshot.root().path, root.join("sub"));
                assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(3));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "scoped paged MFT view did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(scoped);
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        let fallback = LocalScanFeed::start_direct_source_with_limits(
            visitor_client.clone(),
            root.clone(),
            false,
            true,
            Some((1, 1)),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = fallback.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active && fallback.has_remote_page() {
                let snapshot = state.snapshot.unwrap();
                assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(3));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "bounded direct view did not switch to pages"
            );
            thread::sleep(Duration::from_millis(5));
        }
        valid.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = fallback.view.borrow().clone();
            if state.problem.is_some() {
                assert!(state.paged_ready.is_none());
                assert!(!fallback.has_remote_page());
                assert!(state.snapshot.is_some());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "invalidated paged MFT view remained visible"
            );
            thread::sleep(Duration::from_millis(5));
        }
        valid.store(true, Ordering::Release);
        drop(fallback);
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        let network_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = network_runtime
            .block_on(
                api::ListenerConfig {
                    port: 0,
                    ..Default::default()
                }
                .bind(api.clone()),
            )
            .unwrap();
        let address = *listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = network_runtime.spawn(listener.serve(async {
            let _ = stopped.await;
        }));
        let network_client = api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let remote_fallback = LocalScanFeed::start_direct_source_with_limits(
            network_client,
            root.clone(),
            false,
            false,
            Some((1, 1)),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = remote_fallback.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active && remote_fallback.has_remote_page() {
                assert_eq!(state.progress.kind, LoadingKind::RemoteMftDirectory);
                assert_eq!(
                    state.snapshot.unwrap().root().subtree_bytes.apparent,
                    Bytes::Partial(3)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "remote read-only view did not switch to pages"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(remote_fallback);
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        block.store(true, Ordering::Release);
        entered.store(false, Ordering::Release);
        runtime.block_on(async {
            let mut read = Box::pin(crate::api::direct_snapshot::visit_existing_observed(
                &visitor_client, &root, &tracker, &visitor,
            ));
            tokio::select! {
                result = &mut read => panic!("visitor unexpectedly finished: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(5), async {
                    while !entered.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(5)).await; }
                }) => result.expect("visitor did not reach blocked page"),
            }
            drop(read);
        });
        let (cancelled, _) = visitor.project(&existing_page).unwrap();
        assert_eq!(cancelled.root().subtree_bytes.apparent, Bytes::Unknown);
        assert!(
            std::fs::read_dir(local_stage.path())
                .unwrap()
                .next()
                .is_none()
        );
        block.store(false, Ordering::Release);
        runtime
            .block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    visitor_client.verify_direct_mft_root(&root, &handle.instance),
                )
                .await
            })
            .unwrap()
            .unwrap();
        entered.store(false, Ordering::Release);
        slow.store(true, Ordering::Release);
        linked.store(true, Ordering::Release);
        let nested = LocalScanFeed::start_direct_source_with_limits(
            visitor_client.clone(),
            root.clone(),
            false,
            true,
            Some((1, 16 * 1024 * 1024)),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = nested.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.entry(EntryId(2)).is_some())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "initial direct directory did not load"
            );
            thread::sleep(Duration::from_millis(5));
        }
        nested.browse_remote_directory(Some(EntryId(2)));
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = nested.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if let Some(snapshot) = state.snapshot.as_ref()
                && let Some(selected) = nested.take_handoff_focus(snapshot)
            {
                assert_eq!(snapshot.entry(selected).unwrap().path, root.join("sub"));
                assert_eq!(
                    nested
                        .remote_page
                        .as_ref()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .page
                        .directory
                        .entry
                        .id,
                    selected
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "nested directory was not restored after paging handoff"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(nested);
        let settled =
            super::super::direct_totals::DirectReadTotals::with_hardlink_settlement(&handle);
        runtime
            .block_on(crate::api::direct_snapshot::visit_existing_observed(
                &visitor_client,
                &root,
                &tracker,
                &settled,
            ))
            .unwrap();
        let (settled_page, _) = settled.project(&existing_page).unwrap();
        assert_eq!(
            settled_page.root().subtree_bytes.apparent,
            Bytes::Partial(8)
        );
        assert_eq!(
            settled_page
                .entry(EntryId(2))
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Partial(8)
        );
        let paged_linked =
            LocalScanFeed::start_local_direct_paged(visitor_client.clone(), root.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = paged_linked.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active && paged_linked.has_remote_page() {
                let snapshot = state.snapshot.unwrap();
                assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(8));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "paged hard-link totals did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let child = paged_linked
            .view
            .borrow()
            .snapshot
            .as_ref()
            .unwrap()
            .entries()
            .find(|entry| entry.path == root.join("sub"))
            .unwrap()
            .id;
        paged_linked.browse_remote_directory(Some(child));
        let deadline = Instant::now() + Duration::from_secs(8);
        let first = loop {
            let page = paged_linked
                .remote_page
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .clone();
            if let Some(page) = page
                && page.page.directory.entry.id == child
            {
                assert!(page.page.next.is_some());
                break page.page.children[0].entry.id;
            }
            assert!(Instant::now() < deadline, "paged child did not load");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(paged_linked.browse_remote_page(true));
        loop {
            let page = paged_linked
                .remote_page
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .clone();
            if let Some(page) = page
                && page.page.children[0].entry.id != first
            {
                assert!(page.page.previous.is_some());
                break;
            }
            assert!(Instant::now() < deadline, "next direct page did not load");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(paged_linked.browse_remote_page(false));
        loop {
            let page = paged_linked
                .remote_page
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .clone();
            if let Some(page) = page
                && page.page.children[0].entry.id == first
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "previous direct page did not load"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(paged_linked);
        assert!(
            std::fs::read_dir(local_stage.path())
                .unwrap()
                .next()
                .is_some()
        );
        crate::api::direct_snapshot::DirectReadObserver::invalidate(&settled);
        assert!(
            std::fs::read_dir(local_stage.path())
                .unwrap()
                .next()
                .is_none()
        );
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        let linked_feed = LocalScanFeed::start_local_direct(
            api::Client::in_process(api.clone())
                .with_direct_stage_directory(local_stage.path().to_owned()),
            root.clone(),
        )
        .unwrap();
        let linked_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = linked_feed.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.root().subtree_bytes.apparent == Bytes::Partial(8)
                })
            {
                break;
            }
            assert!(
                Instant::now() < linked_deadline,
                "linked MFT totals did not finish"
            );
            thread::sleep(Duration::from_millis(5));
        }
        linked_feed.browse_remote_directory(Some(EntryId(2)));
        loop {
            let state = linked_feed.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .entry(EntryId(4))
                        .is_some_and(|entry| entry.subtree_bytes.apparent == Bytes::Partial(5))
                        && snapshot
                            .entry(EntryId(5))
                            .is_some_and(|entry| entry.subtree_bytes.apparent == Bytes::Unknown)
                })
            {
                break;
            }
            assert!(
                Instant::now() < linked_deadline,
                "linked MFT page did not settle"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        mutated.store(true, Ordering::Release);
        linked_feed.browse_remote_directory(None);
        let changed_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = linked_feed.view.borrow().clone();
            if !state.active
                && state
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.entry(EntryId(3)).is_none())
            {
                break;
            }
            assert!(state.problem.is_none(), "{:?}", state.problem);
            assert!(
                Instant::now() < changed_deadline,
                "linked MFT root did not reload"
            );
            thread::sleep(Duration::from_millis(5));
        }
        linked_feed.browse_remote_directory(Some(EntryId(2)));
        loop {
            let state = linked_feed.view.borrow().clone();
            if state.problem.is_some() {
                assert_eq!(
                    state
                        .snapshot
                        .as_ref()
                        .unwrap()
                        .root()
                        .subtree_bytes
                        .apparent,
                    Bytes::Unknown
                );
                break;
            }
            assert!(
                Instant::now() < changed_deadline,
                "changed visible file was not rejected"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(linked_feed);
        mutated.store(false, Ordering::Release);
        linked.store(false, Ordering::Release);
        slow.store(false, Ordering::Release);
        drop(existing);
        block.store(true, Ordering::Release);
        slow.store(true, Ordering::Release);
        let local = LocalScanFeed::start_local_direct(
            api::Client::in_process(api.clone())
                .with_direct_stage_directory(local_stage.path().to_owned()),
            root.clone(),
        )
        .unwrap();
        let local_deadline = Instant::now() + Duration::from_secs(8);
        while !entered.load(Ordering::Acquire) {
            assert!(
                Instant::now() < local_deadline,
                "local MFT traversal did not begin"
            );
            thread::sleep(Duration::from_millis(5));
        }
        {
            let state = local.view.borrow();
            assert!(state.active);
            assert!(
                state.snapshot.is_some(),
                "the TUI must show its map while loading"
            );
        }
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        block.store(false, Ordering::Release);
        loop {
            let state = local.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.root().subtree_bytes.apparent == Bytes::Partial(3)
                        && snapshot
                            .entry(EntryId(2))
                            .is_some_and(|entry| entry.subtree_bytes.apparent == Bytes::Partial(3))
                })
            {
                break;
            }
            assert!(
                Instant::now() < local_deadline,
                "partial MFT totals did not appear while loading"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let mut last_partial = (3, Instant::now());
        let mut saw_later_partial = false;
        loop {
            let state = local.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if state.active
                && let Some(Bytes::Partial(value)) = state
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.root().subtree_bytes.apparent)
                && value != last_partial.0
            {
                assert!(
                    last_partial.1.elapsed() >= Duration::from_millis(250),
                    "partial maps arrived too quickly"
                );
                saw_later_partial = true;
                last_partial = (value, Instant::now());
            }
            if !state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.root().subtree_bytes.apparent == Bytes::Partial(15)
                        && snapshot
                            .entry(EntryId(2))
                            .is_some_and(|entry| entry.subtree_bytes.apparent == Bytes::Partial(15))
                })
            {
                assert!(saw_later_partial, "later partial totals were never shown");
                break;
            }
            assert!(
                Instant::now() < local_deadline,
                "local MFT totals did not load"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        let local_deadline = Instant::now() + Duration::from_secs(8);
        local.browse_remote_directory(Some(EntryId(2)));
        loop {
            let state = local.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .entry(EntryId(3))
                        .is_some_and(|entry| entry.subtree_bytes.apparent == Bytes::Partial(3))
                        && snapshot
                            .entry(EntryId(2))
                            .is_some_and(|entry| entry.subtree_bytes.apparent == Bytes::Partial(15))
                })
            {
                break;
            }
            assert!(
                Instant::now() < local_deadline,
                "local MFT child totals did not load"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        drop(local);
        fail_later.store(true, Ordering::Release);
        let failing = LocalScanFeed::start_local_direct(
            api::Client::in_process(api.clone())
                .with_direct_stage_directory(local_stage.path().to_owned()),
            root.clone(),
        )
        .unwrap();
        let failure_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = failing.view.borrow().clone();
            if state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.root().subtree_bytes.apparent == Bytes::Partial(3)
                })
            {
                break;
            }
            assert!(
                state.problem.is_none(),
                "failure arrived before partial totals: {:?}",
                state.problem
            );
            assert!(
                Instant::now() < failure_deadline,
                "failure fixture did not publish partial totals"
            );
            thread::sleep(Duration::from_millis(5));
        }
        loop {
            let state = failing.view.borrow().clone();
            if state.problem.is_some() {
                let snapshot = state
                    .snapshot
                    .expect("the view retains a placeholder or page");
                assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Unknown);
                if let Some(directory) = snapshot.entry(EntryId(2)) {
                    assert_eq!(directory.subtree_bytes.apparent, Bytes::Unknown);
                }
                break;
            }
            assert!(
                Instant::now() < failure_deadline,
                "injected traversal failure was not reported"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scan_calls.load(Ordering::Acquire), 0);
        drop(failing);
        fail_later.store(false, Ordering::Release);
        slow.store(false, Ordering::Release);
        entered.store(false, Ordering::Release);
        let feed =
            LocalScanFeed::start_direct(api::Client::in_process(api.clone()), root.clone(), true)
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = feed.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && state
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.entry(EntryId(2)).is_some())
            {
                break;
            }
            assert!(Instant::now() < deadline, "direct root did not load");
            thread::sleep(Duration::from_millis(5));
        }
        let live_client = api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let live_paged = LocalScanFeed::start_direct_source_with_limits(
            live_client,
            root.clone(),
            true,
            false,
            Some((1, 1)),
        )
        .unwrap();
        let paged_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = live_paged.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active && live_paged.has_remote_page() {
                assert!(state.following);
                let snapshot = state.snapshot.unwrap();
                assert_eq!(
                    live_paged.take_handoff_focus(&snapshot),
                    Some(snapshot.root().id)
                );
                break;
            }
            assert!(
                Instant::now() < paged_deadline,
                "live direct view did not switch to pages"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let child = live_paged
            .view
            .borrow()
            .snapshot
            .as_ref()
            .unwrap()
            .entries()
            .find(|entry| entry.path == root.join("sub"))
            .unwrap()
            .id;
        live_paged.browse_remote_directory(Some(child));
        loop {
            let page = live_paged
                .remote_page
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .clone();
            if page
                .as_ref()
                .is_some_and(|page| page.page.directory.entry.id == child)
            {
                break;
            }
            assert!(
                Instant::now() < paged_deadline,
                "live paged child did not load"
            );
            thread::sleep(Duration::from_millis(5));
        }
        follow_size.store(11, Ordering::Release);
        loop {
            let state = live_paged.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.entries().any(|entry| {
                    entry.path == root.join("sub/leaf")
                        && entry.observed_bytes.apparent == Bytes::Known(11)
                })
            }) {
                break;
            }
            assert!(
                Instant::now() < paged_deadline,
                "live paged update did not arrive"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(live_paged);
        let deadline = Instant::now() + Duration::from_secs(8);
        feed.browse_remote_directory(Some(EntryId(2)));
        loop {
            let state = feed.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .entry(EntryId(3))
                        .is_some_and(|entry| entry.parent == Some(EntryId(2)))
                })
            {
                break;
            }
            assert!(Instant::now() < deadline, "direct child did not load");
            thread::sleep(Duration::from_millis(5));
        }
        {
            let state = feed.view.borrow();
            let snapshot = state.snapshot.as_deref();
            assert_eq!(
                direct_browse_path(snapshot, Some(EntryId(2)), &root),
                Some(root.join("sub"))
            );
            assert_eq!(direct_browse_path(snapshot, Some(EntryId(3)), &root), None);
            assert_eq!(
                direct_browse_path(snapshot, Some(EntryId(2)), &root.join("other")),
                None
            );
        }
        feed.browse_remote_directory(None);
        loop {
            let state = feed.view.borrow().clone();
            if root_calls.load(Ordering::Acquire) >= 2
                && !state.active
                && state
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.entry(EntryId(3)).is_none())
            {
                break;
            }
            assert!(Instant::now() < deadline, "direct parent did not reload");
            thread::sleep(Duration::from_millis(5));
        }
        block.store(true, Ordering::Release);
        feed.browse_remote_directory(Some(EntryId(2)));
        while !entered.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        feed.browse_remote_directory(None);
        while root_calls.load(Ordering::Acquire) < 3 {
            assert!(
                Instant::now() < deadline,
                "cancelled navigation did not return to root"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(feed.view.borrow().problem.is_none());
        valid.store(false, Ordering::Release);
        loop {
            let state = feed.view.borrow().clone();
            if let Some(problem) = &state.problem {
                assert!(state.active && state.following);
                let snapshot = state.snapshot.unwrap();
                assert!(snapshot.entry(EntryId(2)).is_some());
                assert!(snapshot.entries().all(|entry| entry.stale));
                assert!(problem.contains("Stale view"));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "direct checkpoint invalidation was not observed"
            );
            thread::sleep(Duration::from_millis(5));
        }
        valid.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = feed.view.borrow().clone();
            if state.problem.is_none()
                && !state.active
                && state
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.entry(EntryId(2)).is_some())
            {
                break;
            }
            assert!(Instant::now() < deadline, "direct view did not reconnect");
            thread::sleep(Duration::from_millis(5));
        }
        // The server can withdraw a generation while a directory request is
        // still blocked. Invalidation must mark the old view stale and cancel
        // that request rather than waiting for the page to finish.
        entered.store(false, Ordering::Release);
        feed.browse_remote_directory(Some(EntryId(2)));
        let page_deadline = Instant::now() + Duration::from_secs(4);
        while !entered.load(Ordering::Acquire) {
            assert!(Instant::now() < page_deadline, "child page did not block");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(api.detach_direct_instance(&root, &instance).unwrap());
        let invalidation_deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let state = feed.view.borrow().clone();
            if state.problem.is_some()
                && state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.entry(EntryId(2)).is_some()
                        && snapshot.entries().all(|entry| entry.stale)
                })
            {
                break;
            }
            assert!(
                Instant::now() < invalidation_deadline,
                "blocked page hid invalidation"
            );
            thread::sleep(Duration::from_millis(5));
        }
        walk_enabled.store(true, Ordering::Release);
        let fallback_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let state = feed.view.borrow().clone();
            if state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.root().path == root.join("sub")
                    && snapshot
                        .entries()
                        .any(|entry| entry.path == root.join("sub/leaf"))
            }) {
                break;
            }
            assert!(
                Instant::now() < fallback_deadline,
                "selected directory was not retained during fallback: {:?}",
                state.problem
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(feed);
        let _ = shutdown.send(());
        network_runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        });
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn replacement_preview_without_page_clears_previous_attempt() {
        let root = tempfile::tempdir().unwrap();
        let placeholder = LocalScanFeed::placeholder(root.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let old_snapshot = LocalScanFeed::placeholder(other.path()).unwrap();
        let mut view = LocalScanView {
            snapshot: Some(old_snapshot.clone()),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::Files,
                completed: 4,
                total: Some(9),
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        let mut epoch = Some(7);
        let descriptor = crate::api::PreviewDescriptor {
            epoch: 8,
            revision: crate::index::Revision(1),
            files_sized: 2,
            files_found: 3,
            discovery_complete: false,
        };
        view.apply_remote_page(&placeholder, &mut epoch, descriptor, None, None);
        assert!(Arc::ptr_eq(view.snapshot.as_ref().unwrap(), &placeholder));
        assert_eq!(epoch, Some(8));
        assert_eq!(view.progress.completed, 2);
        assert_eq!(view.progress.total, Some(3));
    }

    #[test]
    fn remote_page_projection_keeps_observations_and_marks_directories_partial() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let mut index = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let observation = crate::scan::Observation {
            path: root.clone(),
            kind: EntryKind::Directory,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Known(0),
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        index.accept(ScanEvent::Observed(&observation)).unwrap();
        let child = crate::scan::Observation {
            path: root.join("child"),
            kind: EntryKind::File,
            ..observation.clone()
        };
        index.accept(ScanEvent::Observed(&child)).unwrap();
        let second = crate::scan::Observation {
            path: root.join("second"),
            ..child.clone()
        };
        index.accept(ScanEvent::Observed(&second)).unwrap();
        let handle = index.publish(1, crate::index::Revision(0)).unwrap();
        let observed = handle.directory(None, None, None, 1).unwrap().unwrap();
        let page = crate::api::PreviewDirectoryPage {
            ancestors: observed.ancestors,
            page: crate::api::DirectoryPage {
                watermark: handle.revision,
                reference_at: observed.reference_at,
                directory: observed.directory,
                children: observed.children,
                next: observed.next,
                previous: observed.previous,
            },
        };
        let mut replaced = page.page.directory.clone();
        assert!(same_preview_directory(&page.page.directory, &replaced));
        replaced.entry.path = root.join("replacement");
        assert!(!same_preview_directory(&page.page.directory, &replaced));
        let snapshot = provisional_page_snapshot(page.clone()).unwrap();
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.entries().count(), 2);
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PREVIEW_PAGE_LIMIT_MESSAGE)
        );
        let cursor = page.page.next.unwrap();
        let (sender, view) = watch::channel(LocalScanView {
            snapshot: Some(Arc::new(snapshot)),
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::Files,
                completed: 1,
                total: Some(2),
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        });
        let selected = Arc::new(Mutex::new(crate::api::PreviewBrowse::default()));
        let feed = LocalScanFeed {
            view,
            stop: Arc::new(AtomicBool::new(false)),
            remote_directory: Some(selected.clone()),
            remote_page: Some(Arc::new(Mutex::new(Some(page)))),
            handoff_focus: None,
        };
        let snapshot = feed.view.borrow().snapshot.clone().unwrap();
        let mut before = snapshot.root().clone();
        before.object = Some(crate::snapshot::ObjectId { volume: 1, file: 2 });
        let mut after = before.clone();
        assert!(same_handoff_directory(&before, &after));
        after.object = Some(crate::snapshot::ObjectId { volume: 1, file: 3 });
        assert!(!same_handoff_directory(&before, &after));
        after.object = None;
        assert!(!same_handoff_directory(&before, &after));
        after = before.clone();
        after.path.push("replacement");
        assert!(!same_handoff_directory(&before, &after));
        let focus = Arc::new(Mutex::new(Some(DirectHandoffFocus {
            target: snapshot.root().clone(),
            ready: Some((snapshot.clone(), snapshot.root().id)),
        })));
        let mut feed = feed;
        feed.handoff_focus = Some(focus);
        let stale = Arc::new((*snapshot).clone());
        assert_eq!(feed.take_handoff_focus(&stale), None);
        feed.browse_remote_directory(Some(EntryId(7)));
        assert_eq!(selected.lock().unwrap().directory, None);
        assert!(!feed.browse_remote_page(true));
        assert_eq!(selected.lock().unwrap().after, None);
        assert_eq!(feed.take_handoff_focus(&snapshot), Some(snapshot.root().id));
        assert_eq!(feed.take_handoff_focus(&snapshot), None);
        assert!(feed.has_remote_pages());
        assert!(feed.browse_remote_page(true));
        assert_eq!(selected.lock().unwrap().after, Some(cursor));
        assert!(!feed.has_remote_pages());
        feed.browse_remote_directory(Some(EntryId(7)));
        assert_eq!(selected.lock().unwrap().after, None);
        drop(sender);
    }

    #[test]
    fn clearing_remote_preview_discards_previous_generation_progress() {
        let root = tempfile::tempdir().unwrap();
        let placeholder = LocalScanFeed::placeholder(root.path()).unwrap();
        let mut view = LocalScanView {
            snapshot: None,
            paged_ready: None,
            remote_revision: None,
            remote_follow: None,
            authority: None,
            progress: LoadingProgress {
                kind: LoadingKind::Files,
                completed: 12,
                total: Some(20),
            },
            active: true,
            following: false,
            problem: None,
            fallback_reason: None,
            provider: None,
        };
        view.clear_remote_preview(&placeholder);
        assert!(Arc::ptr_eq(view.snapshot.as_ref().unwrap(), &placeholder));
        assert!(matches!(view.progress.kind, LoadingKind::RemoteIndex));
        assert_eq!(view.progress.completed, 0);
        assert_eq!(view.progress.total, None);
    }

    #[test]
    fn failed_generation_discards_provisional_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let initial = LocalScanFeed::placeholder(root.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let provisional = LocalScanFeed::placeholder(other.path()).unwrap();
        let preview = crate::index::preview::PreviewIndex::new(root.path().to_owned()).unwrap();
        let mut view = LocalScanView {
            snapshot: Some(provisional),
            paged_ready: Some(PagedLocalReady {
                database: preview.database(),
                root: root.path().to_owned(),
                revision: preview.revision(),
                preview: Some(preview.owner()),
                database_owner: None,
                opened: None,
            }),
            remote_revision: None,
            remote_follow: None,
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
            remote_revision: None,
            remote_follow: None,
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
            remote_directory: None,
            remote_page: None,
            handoff_focus: None,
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
            if !state.active
                && let Some(snapshot) = state.snapshot
            {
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

    #[test]
    fn local_index_feed_hands_large_snapshots_to_paged_reader() {
        check_local_index_paged_handoff(false);
    }

    #[test]
    fn local_index_feed_falls_back_to_paging_after_preview_limit() {
        check_local_index_paged_handoff(true);
    }

    fn check_local_index_paged_handoff(after_preview_limit: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"old").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = dir.path().join("index.sqlite3");
        let index = crate::index::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        std::fs::write(root.join("file"), b"changed after indexing").unwrap();
        let feed = if after_preview_limit {
            LocalScanFeed::start_index_with_limits(root.clone(), database, 100, 1)
        } else {
            LocalScanFeed::start_index_with_limit(root.clone(), database, 1)
        }
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let ready = loop {
            let state = feed.view.borrow().clone();
            if let Some(ready) = state.paged_ready {
                assert!(!state.active);
                assert!(state.problem.is_none());
                break ready;
            }
            assert!(state.problem.is_none(), "{:?}", state.problem);
            assert!(Instant::now() < deadline, "paged handoff did not arrive");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(ready.revision, revision);
        let opened = ready.opened.unwrap().lock().unwrap().take().unwrap();
        let found = opened
            .local
            .index()
            .read()
            .unwrap()
            .by_path(&root, &root.join("file"))
            .unwrap()
            .unwrap();
        assert_eq!(found.entry.observed_bytes.apparent, Bytes::Known(3));
        assert_eq!(opened.local.index().read().unwrap().watermark(), revision);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let page = runtime
            .block_on(
                opened
                    .local
                    .client()
                    .directory(&crate::api::DirectoryRequest {
                        root: opened.initial.source.path.clone(),
                        directory: Some(opened.initial.directory.id),
                        after: None,
                        before: None,
                        limit: 20,
                        watermark: Some(revision),
                    }),
            )
            .unwrap();
        assert!(
            page.children
                .iter()
                .any(|entry| entry.entry.path == root.join("file"))
        );
        drop(opened);
        drop(feed);
    }

    #[cfg(unix)]
    #[test]
    fn local_index_feed_retries_a_failed_load_at_the_same_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"indexed").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let database = dir.path().join("index.sqlite3");
        let index = crate::index::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        drop(index);

        let alias = dir.path().join("alias");
        let feed = LocalScanFeed::start_index(alias.clone(), database).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while feed.view.borrow().problem.is_none() {
            assert!(
                Instant::now() < deadline,
                "missing root did not report an error"
            );
            thread::sleep(Duration::from_millis(10));
        }
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        loop {
            let state = feed.view.borrow().clone();
            if !state.active
                && let Some(snapshot) = state.snapshot
            {
                assert!(state.problem.is_none());
                assert!(
                    snapshot
                        .entries()
                        .any(|entry| entry.path == root.join("file"))
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "index did not recover: {:?}",
                state.problem
            );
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
        std::fs::create_dir(root.join("selected")).unwrap();
        std::fs::write(root.join("selected/old"), b"old").unwrap();
        std::fs::write(root.join("outside"), b"outside").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let base = index.read().unwrap().watermark();
        let old_snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
        assert!(base > Revision(0));
        std::fs::remove_file(root.join("selected/old")).unwrap();
        std::fs::write(root.join("selected/fresh"), b"fresh").unwrap();
        let pending = Arc::new(Pending {
            root: root.clone(),
            completion: Mutex::new(None),
        });
        let api = Api::new(index.clone(), pending.clone()).unwrap();
        let listener = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = *listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let server = tokio::spawn(listener.serve(std::future::pending()));
        let mut feed = LocalScanFeed::start_remote_refresh(client, root.join("selected")).unwrap();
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
                    assert_eq!(
                        state.snapshot.as_ref().unwrap().root().path,
                        root.join("selected")
                    );
                    assert!(
                        !state
                            .snapshot
                            .as_ref()
                            .unwrap()
                            .entries()
                            .any(|entry| entry.path.ends_with("outside"))
                    );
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
        std::fs::write(root.join("selected/paged-only"), b"paged").unwrap();
        let mut paged = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        for path in [
            &root,
            &root.join("selected"),
            &root.join("selected/paged-only"),
        ] {
            let (observation, issues) = crate::scan::observe_file(path).unwrap();
            assert!(issues.is_empty());
            paged.accept(ScanEvent::Observed(&observation)).unwrap();
        }
        api.preview(Preview::Paged(paged.publish(77, base).unwrap()));
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow_and_update().clone();
                if state.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .entries()
                        .any(|entry| entry.path.ends_with("paged-only"))
                }) {
                    assert!(state.active);
                    let snapshot = state.snapshot.unwrap();
                    assert_eq!(snapshot.root().path, root.join("selected"));
                    assert!(snapshot.entries().all(|entry| !entry.path.ends_with("old")));
                    break;
                }
                feed.view.changed().await.unwrap();
            }
        })
        .await
        .expect("paged scan data did not reach the TUI feed");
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
        let mut feed = LocalScanFeed::start_direct_refresh(
            Client::new(&format!("http://{address}"), None, None).unwrap(),
            root.join("selected"),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while pending.completion.lock().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        api.publish_revisions(&[revision]).unwrap();
        pending
            .completion
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Ok(()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = feed.view.borrow_and_update().clone();
                if !state.active {
                    assert!(state.problem.is_none(), "{:?}", state.problem);
                    let follow = state.remote_follow.unwrap();
                    assert_eq!(follow.root, root);
                    assert_eq!(follow.revision, Some(revision));
                    let snapshot = state.snapshot.unwrap();
                    assert_eq!(snapshot.root().path, root.join("selected"));
                    assert_eq!(Some(snapshot.root().id), follow.directory);
                    assert!(
                        !snapshot
                            .entries()
                            .any(|entry| entry.path.ends_with("outside"))
                    );
                    break;
                }
                feed.view.changed().await.unwrap();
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
        let cancelled = AtomicBool::new(true);
        let error = match finish_local_refresh(&index, &database, &root, 1, || {
            cancelled.load(Ordering::Acquire)
        }) {
            Ok(_) => panic!("cancelled handoff should fail"),
            Err(error) => error,
        };
        assert!(matches!(
            error.downcast_ref::<crate::index::Error>(),
            Some(crate::index::Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted
        ));
        // The third check occurs immediately after the first page is read.
        let checks = std::cell::Cell::new(0);
        let error = match finish_local_refresh(&index, &database, &root, 1, || {
            checks.set(checks.get() + 1);
            checks.get() == 3
        }) {
            Ok(_) => panic!("handoff should stop after cancellation during paging"),
            Err(error) => error,
        };
        assert_eq!(checks.get(), 3);
        assert!(matches!(
            error.downcast_ref::<crate::index::Error>(),
            Some(crate::index::Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted
        ));
        let FinishedLocalRefresh::Paged(ready) =
            finish_local_refresh(&index, &database, &root, 1, || false).unwrap()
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
            finish_local_refresh(&index, &database, &root, 1, || false).unwrap(),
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
    fn preview_reuse_requires_complete_uncancelled_scan() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = crate::index::Index::open(fixture.path().join("index.sqlite")).unwrap();
        let mut staged = index
            .scan_staged(&root, &[], 1, false, |_| ControlFlow::Continue(()))
            .unwrap();
        let cancelled = AtomicBool::new(false);
        assert!(reusable_local_stage(&staged, &cancelled).unwrap());
        let (position, mut directory) = staged.stage.find(&root).unwrap().unwrap();
        directory.entry.coverage = Coverage::Partial;
        staged.stage.finish_directory(position, &directory).unwrap();
        assert!(!reusable_local_stage(&staged, &cancelled).unwrap());
        directory.entry.coverage = Coverage::Complete;
        directory.retain_missing = true;
        staged.stage.finish_directory(position, &directory).unwrap();
        assert!(!reusable_local_stage(&staged, &cancelled).unwrap());
        directory.retain_missing = false;
        staged.stage.finish_directory(position, &directory).unwrap();
        staged.failed_paths.insert(root.join("file"));
        assert!(!reusable_local_stage(&staged, &cancelled).unwrap());
        staged.failed_paths.clear();
        staged.root_error = Some(io::Error::other("incomplete root"));
        assert!(!reusable_local_stage(&staged, &cancelled).unwrap());
        staged.root_error = None;
        cancelled.store(true, Ordering::Release);
        assert_eq!(
            reusable_local_stage(&staged, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn ephemeral_scan_keeps_index_until_last_reader_closes() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("fresh"), b"data").unwrap();
        std::fs::hard_link(root.join("fresh"), root.join("alias")).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let baseline = crate::index::Index::open(fixture.path().join("baseline.sqlite")).unwrap();
        let update = baseline
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        baseline.commit_revision(&[update]).unwrap();
        let baseline_snapshot = baseline.read().unwrap().snapshot(&root).unwrap().unwrap();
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
        assert!(
            ready
                .database
                .to_string_lossy()
                .contains("zdirstat-preview-"),
            "a complete ephemeral walk should retain its preview database"
        );
        let directory = ready.database.parent().unwrap().to_owned();
        let local =
            crate::api::LocalIndex::open_with_owner(&ready.database, ready.database_owner.clone())
                .unwrap();
        let read = local.index().read().unwrap();
        let fresh = read.by_path(&root, &root.join("fresh")).unwrap().unwrap();
        let alias = read.by_path(&root, &root.join("alias")).unwrap().unwrap();
        assert!(fresh.entry.object.is_some());
        assert_eq!(fresh.entry.object, alias.entry.object);
        assert_eq!(fresh.entry.observed_bytes, alias.entry.observed_bytes);
        assert!(read.completed_scan(&root).unwrap().is_some());
        let completed_snapshot = read.snapshot(&root).unwrap().unwrap();
        assert_eq!(fresh.entry.parent, Some(completed_snapshot.root().id));
        assert_eq!(alias.entry.parent, Some(completed_snapshot.root().id));
        let normalize = |snapshot: &Snapshot| {
            let mut entries: Vec<_> = snapshot.entries().cloned().collect();
            for entry in &mut entries {
                entry.id = EntryId(0);
                entry.parent = None;
                entry.observed_at = None;
            }
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            entries
        };
        assert_eq!(
            normalize(&completed_snapshot),
            normalize(&baseline_snapshot)
        );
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
