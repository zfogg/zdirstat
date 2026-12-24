//! Full, bounded provisional text snapshots from direct-MFT directory pages.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use super::{Client, DirectDirectoryPager, Error, direct_live::DirectLiveEvent};
use crate::{
    flow::{InputFlowThrottle, TimedGate},
    loading::{LoadingKind, LoadingProgress, LoadingReporter},
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, Snapshot,
        SnapshotTimes,
    },
};
use futures_util::{Stream, StreamExt};

const MAX_ENTRIES: usize = 1_000_000;
const MAX_PATH_BYTES: usize = 256 * 1024 * 1024;
// Remote clients cannot safely place their staging files under a root scanned
// by a separate service. Bound the anonymous SQLite database instead.
const MAX_REMOTE_STAGE_BYTES: u64 = 256 * 1024 * 1024;
const SNAPSHOT_ATTEMPTS: usize = 3;
const SNAPSHOT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// New file observations received after discovery, bounded independently of
/// the full snapshot. Initial discovery events are not newer than pages and
/// must not overwrite them.
struct PendingUpdates {
    scope: PathBuf,
    entries: HashMap<EntryId, (Entry, usize)>,
    paths: HashMap<PathBuf, EntryId>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl PendingUpdates {
    fn new(scope: PathBuf) -> Self {
        Self {
            scope,
            entries: HashMap::new(),
            paths: HashMap::new(),
            bytes: 0,
            max_entries: super::direct_live::MAX_BATCH_ITEMS,
            max_bytes: super::direct_live::MAX_BATCH_BYTES,
        }
    }

    fn accept(&mut self, entries: Vec<crate::index::IndexedEntry>) -> Result<(), Error> {
        for indexed in entries {
            let entry = &indexed.entry;
            if !entry.path.starts_with(&self.scope) || entry.path == self.scope {
                continue;
            }
            if entry.kind != EntryKind::File
                || entry.stale
                || entry.coverage == Coverage::Complete
                || indexed.direct_coverage == Coverage::Complete
                || matches!(entry.subtree_bytes.apparent, Bytes::Known(_))
                || matches!(entry.subtree_bytes.allocated, Bytes::Known(_))
            {
                return Err(Error::DirectResnapshot);
            }
            let size = super::direct_live::encoded_entry_bytes(std::slice::from_ref(&indexed))
                .map_err(|_| Error::DirectResnapshot)?;
            let previous = self.entries.get(&entry.id);
            if let Some((old, _)) = previous {
                if old.path != entry.path
                    || old.parent != entry.parent
                    || old.kind != entry.kind
                    || old.object != entry.object
                    || (old.object.is_none() && old != entry)
                    || matches!((old.observed_at, entry.observed_at), (Some(old), Some(new)) if new < old)
                {
                    return Err(Error::DirectResnapshot);
                }
            } else if self.entries.len() >= self.max_entries
                || self
                    .paths
                    .get(&entry.path)
                    .is_some_and(|id| *id != entry.id)
            {
                return Err(Error::DirectResnapshot);
            }
            let old_bytes = previous.map_or(0, |(_, bytes)| *bytes);
            let total = self
                .bytes
                .checked_sub(old_bytes)
                .and_then(|value| value.checked_add(size))
                .filter(|value| *value <= self.max_bytes)
                .ok_or(Error::DirectResnapshot)?;
            self.bytes = total;
            self.paths.insert(entry.path.clone(), entry.id);
            self.entries.insert(entry.id, (indexed.entry, size));
        }
        Ok(())
    }

    fn take(&mut self) -> HashMap<EntryId, (Entry, usize)> {
        self.bytes = 0;
        self.paths.clear();
        std::mem::take(&mut self.entries)
    }
}

fn apply_pending_updates(
    entries: &mut [Entry],
    mut updates: HashMap<EntryId, (Entry, usize)>,
) -> Result<(), Error> {
    if updates.is_empty() {
        return Ok(());
    }
    for old in entries {
        let Some((updated, _)) = updates.remove(&old.id) else {
            continue;
        };
        if old.path != updated.path
            || old.parent != updated.parent
            || old.kind != updated.kind
            || old.object != updated.object
            || (old.object.is_none() && *old != updated)
        {
            return Err(Error::DirectResnapshot);
        }
        match (old.observed_at, updated.observed_at) {
            (Some(page), Some(update)) if page > update => continue,
            (Some(page), Some(update)) if page == update && *old != updated => {
                return Err(Error::DirectResnapshot);
            }
            (Some(_), Some(_)) => {}
            _ if *old == updated => continue,
            _ => return Err(Error::DirectResnapshot),
        }
        *old = updated;
    }
    if updates.is_empty() {
        Ok(())
    } else {
        Err(Error::DirectResnapshot)
    }
}

fn ensure_no_pending_updates(pending: &Mutex<PendingUpdates>) -> Result<(), Error> {
    if pending
        .lock()
        .map_err(|_| Error::DirectResnapshot)?
        .entries
        .is_empty()
    {
        Ok(())
    } else {
        Err(Error::DirectResnapshot)
    }
}

struct StreamTask(tokio::task::JoinHandle<Result<(), Error>>);
impl Drop for StreamTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct CancelJob(Arc<AtomicBool>);
impl Drop for CancelJob {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Keep receiving invalidations while the CPU-bound snapshot is built. A
/// failed stream cancels and joins the worker before another attempt starts.
async fn run_snapshot_job<T, F>(
    stream: &mut Option<StreamTask>,
    progress: &dyn LoadingReporter,
    job: F,
) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> Result<T, Error> + Send + 'static,
{
    check_loading_cancelled(progress)?;
    let cancel = CancelJob(Arc::new(AtomicBool::new(false)));
    let worker_cancel = cancel.0.clone();
    let mut worker = tokio::task::spawn_blocking(move || job(worker_cancel));
    loop {
        tokio::select! {
            biased;
            _ = loading_cancelled(progress) => {
                cancel.0.store(true, Ordering::Release);
                let _ = (&mut worker).await;
                return Err(Error::Cancelled);
            }
            result = &mut worker => {
                return result.map_err(|error| Error::Protocol(format!("direct snapshot worker failed: {error}")))?;
            }
            result = async { match stream.as_mut() { Some(task) => Some((&mut task.0).await), None => std::future::pending().await } } => {
                let Some(result) = result else { unreachable!() };
                let result = result.map_err(|error| Error::Protocol(format!("direct MFT stream task failed: {error}"))).and_then(|value| value);
                match result {
                    Ok(()) => *stream = None,
                    Err(error) => {
                        cancel.0.store(true, Ordering::Release);
                        let _ = (&mut worker).await;
                        return Err(error);
                    }
                }
            }
        }
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Acquire) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

fn check_loading_cancelled(progress: &dyn LoadingReporter) -> Result<(), Error> {
    if progress.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

async fn loading_cancelled(progress: &dyn LoadingReporter) {
    while !progress.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn cancellable<T>(
    progress: &dyn LoadingReporter,
    future: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::select! {
        biased;
        _ = loading_cancelled(progress) => Err(Error::Cancelled),
        result = future => result,
    }
}

// Discovery can finish before the directory pages have all been read. Keep
// the subscription alive until then so an invalidated generation interrupts a
// pending page request. Older servers close normally after Finished; in that
// case the final root verification remains the compatibility fence.
async fn monitor_direct_events<S>(
    events: S,
    updates: Arc<Mutex<PendingUpdates>>,
) -> Result<(), Error>
where
    S: Stream<Item = Result<DirectLiveEvent, Error>>,
{
    futures_util::pin_mut!(events);
    let mut finished = false;
    while let Some(event) = events.next().await {
        match event {
            Ok(DirectLiveEvent::Finished { .. }) => finished = true,
            Ok(DirectLiveEvent::Invalidated { .. }) => return Err(Error::DirectResnapshot),
            Ok(DirectLiveEvent::Batch { entries, .. }) if finished => {
                updates
                    .lock()
                    .map_err(|_| Error::DirectResnapshot)?
                    .accept(entries)?;
            }
            Ok(DirectLiveEvent::Batch { .. }) => {}
            Err(Error::Disconnected) if finished => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    if finished {
        Ok(())
    } else {
        Err(Error::DirectResnapshot)
    }
}

/// Resolve the requested scope, subscribe before reading pages, and drain the
/// bounded stream concurrently. Directory pages are the initial snapshot;
/// stream gaps or an invalidated generation discard that attempt. A limited
/// number of fresh attempts can recover from a concurrently changing source.
pub async fn load(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
) -> Result<Snapshot, Error> {
    retry_resnapshot(progress, SNAPSHOT_RETRY_DELAY, || {
        load_mode(client, requested, progress, true, None)
    })
    .await
}

/// Read direct MFT pages without starting or advancing the background scan.
pub async fn load_existing(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
) -> Result<Snapshot, Error> {
    retry_resnapshot(progress, SNAPSHOT_RETRY_DELAY, || {
        load_mode(client, requested, progress, false, None)
    })
    .await
}

/// Display provisional pages while reading an existing direct-MFT scope.
/// A restart clears the preceding generation before another frame is shown.
pub async fn load_existing_with_preview(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
    publish: &mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>,
) -> Result<Snapshot, Error> {
    let observer = super::direct_preview::ReadPreview::default();
    let mut gate = TimedGate::new(Duration::from_millis(500), Instant::now());
    for number in 0..SNAPSHOT_ATTEMPTS {
        let result = load_mode(
            client,
            requested,
            progress,
            false,
            Some((&observer, &mut *publish, &mut gate)),
        )
        .await;
        match result {
            Ok(snapshot) => return Ok(snapshot),
            Err(error) => {
                observer.invalidate();
                if publish(None).is_break() {
                    return Err(Error::Protocol("direct MFT preview cancelled".into()));
                }
                if !matches!(error, Error::DirectResnapshot) || number + 1 == SNAPSHOT_ATTEMPTS {
                    return Err(error);
                }
                progress.set_progress(LoadingProgress {
                    kind: LoadingKind::RemoteMftDirectory,
                    completed: 0,
                    total: None,
                });
                tokio::time::sleep(SNAPSHOT_RETRY_DELAY.saturating_mul((number + 1) as u32)).await;
            }
        }
    }
    unreachable!("snapshot attempts is nonzero")
}

/// Receives validated, bounded pages from one read-only traversal attempt.
/// An attempt can be restarted, so consumers must discard their previous
/// provisional state on both `begin` and `invalidate`.
pub(crate) trait DirectReadObserver: Send + Sync {
    fn begin(&self, handle: &super::DirectDirectoryHandle) -> Result<(), Error>;
    fn attach_stage(
        &self,
        _stage: Arc<Mutex<super::direct_traversal_stage::DirectTraversalStage>>,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn page(&self, entries: &[crate::index::IndexedEntry]) -> Result<(), Error>;
    /// Settle a bounded amount of final attribution. Return true when done.
    fn finish_batch(&self, _limit: usize) -> Result<bool, Error> {
        Ok(true)
    }
    fn invalidate(&self);
}

struct ReadAttempt<'a> {
    observer: &'a dyn DirectReadObserver,
    complete: bool,
}

impl Drop for ReadAttempt<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.observer.invalidate();
        }
    }
}

/// Visit a read-only MFT tree without retaining a full per-file snapshot.
/// The consumer must settle hard-link attribution before claiming final byte
/// totals; this function only supplies validated, parent-first pages.
pub(crate) async fn visit_existing_observed(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
    observer: &dyn DirectReadObserver,
) -> Result<(), Error> {
    for number in 0..SNAPSHOT_ATTEMPTS {
        let mut attempt = ReadAttempt {
            observer,
            complete: false,
        };
        check_loading_cancelled(progress)?;
        let result = visit_existing_attempt(client, requested, progress, observer).await;
        match result {
            Ok(()) => {
                attempt.complete = true;
                return Ok(());
            }
            Err(error) => {
                drop(attempt);
                if !matches!(error, Error::DirectResnapshot) || number + 1 == SNAPSHOT_ATTEMPTS {
                    return Err(error);
                }
                progress.set_progress(LoadingProgress {
                    kind: LoadingKind::RemoteMftDirectory,
                    completed: 0,
                    total: None,
                });
                cancellable(progress, async {
                    tokio::time::sleep(SNAPSHOT_RETRY_DELAY.saturating_mul((number + 1) as u32))
                        .await;
                    Ok(())
                })
                .await?;
            }
        }
    }
    unreachable!("snapshot attempts is nonzero")
}

async fn visit_existing_attempt(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
    observer: &dyn DirectReadObserver,
) -> Result<(), Error> {
    let handle = wait_for_directory(
        || client.resolve_direct_mft_directory(requested, 1_000_000),
        progress,
    )
    .await?;
    observer.begin(&handle)?;
    let stage = match client.direct_stage_directory() {
        Some(directory) => super::direct_traversal_stage::DirectTraversalStage::new(
            handle.id,
            &handle.path,
            directory,
        )?,
        None => super::direct_traversal_stage::DirectTraversalStage::new_memory(
            handle.id,
            &handle.path,
            MAX_REMOTE_STAGE_BYTES,
        )?,
    };
    let stage = Arc::new(Mutex::new(stage));
    observer.attach_stage(stage.clone())?;
    let mut position = 1usize;
    loop {
        check_loading_cancelled(progress)?;
        let next = stage.lock().map_err(|_| Error::DirectResnapshot)?.next()?;
        let Some((parent, path, _)) = next else { break };
        let mut pager = DirectDirectoryPager::new(
            handle.root.clone(),
            Some(parent),
            Some(handle.instance.clone()),
            256,
        )?;
        while let Some(page) = cancellable(progress, pager.next_page(client)).await? {
            check_loading_cancelled(progress)?;
            if page.entries.iter().any(|item| {
                item.entry.parent != Some(parent)
                    || item.entry.path.parent() != Some(path.as_path())
            }) {
                return Err(Error::DirectResnapshot);
            }
            stage.lock().map_err(|_| Error::DirectResnapshot)?.append(
                parent,
                &page.entries,
                position,
            )?;
            observer.page(&page.entries)?;
            for item in &page.entries {
                if item.entry.kind == EntryKind::File {
                    progress.advance(1);
                }
            }
            position = position
                .checked_add(page.entries.len())
                .ok_or_else(|| Error::Protocol("direct MFT traversal position overflow".into()))?;
        }
    }
    cancellable(
        progress,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    )
    .await?;
    loop {
        check_loading_cancelled(progress)?;
        if observer.finish_batch(256)? {
            break;
        }
        tokio::task::yield_now().await;
    }
    cancellable(
        progress,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    )
    .await?;
    check_loading_cancelled(progress)?;
    progress.finish();
    Ok(())
}

// A changed source generation invalidates an entire attempt. Retry from a
// fresh directory handle rather than mixing pages or observations between
// generations. Other failures must remain visible to the caller immediately.
async fn retry_resnapshot<T, F, Fut>(
    progress: &dyn LoadingReporter,
    delay: Duration,
    mut attempt: F,
) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Error>>,
{
    for number in 0..SNAPSHOT_ATTEMPTS {
        check_loading_cancelled(progress)?;
        match attempt().await {
            Err(Error::DirectResnapshot) if number + 1 < SNAPSHOT_ATTEMPTS => {
                progress.set_progress(LoadingProgress {
                    kind: LoadingKind::RemoteMftDirectory,
                    completed: 0,
                    total: None,
                });
                cancellable(progress, async {
                    tokio::time::sleep(delay.saturating_mul((number + 1) as u32)).await;
                    Ok(())
                })
                .await?;
            }
            result => {
                check_loading_cancelled(progress)?;
                return result;
            }
        }
    }
    unreachable!("snapshot attempts is nonzero")
}

pub(crate) async fn wait_for_directory<F, Fut>(
    mut resolve: F,
    progress: &dyn LoadingReporter,
) -> Result<super::DirectDirectoryHandle, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<super::DirectDirectoryHandle>, Error>>,
{
    let handle = loop {
        check_loading_cancelled(progress)?;
        match cancellable(progress, resolve()).await {
            Ok(Some(handle)) => break handle,
            Ok(None) => return Err(Error::DirectUnavailable),
            Err(Error::DirectStarting { entries_inspected }) => {
                progress.set_progress(LoadingProgress {
                    kind: LoadingKind::RemoteMftRoot,
                    completed: entries_inspected,
                    total: None,
                });
                cancellable(progress, async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(())
                })
                .await?
            }
            Err(error) => return Err(error),
        }
    };
    progress.set_progress(LoadingProgress {
        kind: LoadingKind::RemoteMftDirectory,
        completed: 0,
        total: None,
    });
    Ok(handle)
}

type PreviewSink<'a> = (
    &'a super::direct_preview::ReadPreview,
    &'a mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>,
    &'a mut TimedGate,
);

async fn load_mode(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
    live: bool,
    mut preview: Option<PreviewSink<'_>>,
) -> Result<Snapshot, Error> {
    let handle = wait_for_directory(
        || client.resolve_direct_mft_directory(requested, 1_000_000),
        progress,
    )
    .await?;
    let mut shown = None;
    if let Some((observer, _, _)) = preview.as_mut() {
        observer.begin(&handle)?;
    }
    let pending = Arc::new(Mutex::new(PendingUpdates::new(handle.path.clone())));
    let mut stream = if live {
        let subscription = client
            .subscribe_direct_mft(&handle.root, &handle.instance)
            .await?;
        if subscription.continuity() != handle.continuity {
            return Err(Error::DirectResnapshot);
        }
        let events = futures_util::stream::unfold(subscription, |mut subscription| async move {
            let event = subscription.recv().await;
            Some((event, subscription))
        });
        Some(StreamTask(tokio::spawn(monitor_direct_events(
            events,
            pending.clone(),
        ))))
    } else {
        None
    };
    let started = SystemTime::now();
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    let root = Entry {
        id: handle.id,
        parent: None,
        path: handle.path.clone(),
        kind: EntryKind::Directory,
        object: None,
        observed_bytes: unknown,
        subtree_bytes: unknown,
        descendants: Counts::default(),
        observed_at: None,
        modified_at: None,
        created_at: None,
        coverage: Coverage::Partial,
        stale: false,
    };
    let mut entries = vec![root];
    let mut parents = vec![usize::MAX];
    let mut ids = HashSet::from([handle.id]);
    let mut path_bytes = handle.path.as_os_str().len().saturating_mul(8);
    let mut queue = VecDeque::from([0usize]);
    while let Some(parent_index) = queue.pop_front() {
        let parent = entries[parent_index].id;
        let directory = entries[parent_index].path.clone();
        // Every parent has already been accepted under a unique path. Within
        // that parent, unique native names therefore imply globally unique
        // child paths. Retain names across pages, not copies of all full paths.
        let mut names = HashSet::new();
        let mut pager = DirectDirectoryPager::new(
            handle.root.clone(),
            Some(parent),
            Some(handle.instance.clone()),
            256,
        )?;
        loop {
            let page = pager.next_page(client);
            tokio::pin!(page);
            let page = loop {
                tokio::select! {
                    _ = loading_cancelled(progress) => return Err(Error::Cancelled),
                    result = &mut page => break result?,
                    result = async { match &mut stream { Some(task) => Some((&mut task.0).await), None => std::future::pending().await } } => {
                        let Some(result) = result else { unreachable!() };
                        result.map_err(|error| Error::Protocol(format!("direct MFT stream task failed: {error}")))??;
                        stream = None;
                    }
                }
            };
            let Some(page) = page else { break };
            for (offset, indexed) in page.entries.iter().enumerate() {
                let entry = &indexed.entry;
                if entry.parent != Some(parent)
                    || entry.path.parent() != Some(directory.as_path())
                    || !ids.insert(entry.id)
                    || !entry
                        .path
                        .file_name()
                        .is_some_and(|name| names.insert(name.to_os_string()))
                {
                    return Err(Error::DirectResnapshot);
                }
                path_bytes = path_bytes
                    .checked_add(entry.path.as_os_str().len().saturating_mul(8))
                    .ok_or_else(|| {
                        Error::Protocol("direct MFT snapshot path limit exceeded".into())
                    })?;
                if entries.len().saturating_add(offset) >= MAX_ENTRIES
                    || path_bytes > MAX_PATH_BYTES
                {
                    return Err(Error::Protocol(
                        "direct MFT snapshot exceeds its memory limits".into(),
                    ));
                }
            }
            if let Some((observer, publish, gate)) = preview.as_mut() {
                observer.page(&page.entries)?;
                if !page.entries.is_empty() {
                    gate.changed();
                }
                if gate.take_ready(Instant::now())
                    && let Some((generation, revision, handle, snapshot)) =
                        observer.snapshot_since(shown)?
                {
                    cancellable(
                        progress,
                        client.verify_direct_mft_root(&handle.root, &handle.instance),
                    )
                    .await?;
                    if observer.generation() != generation {
                        return Err(Error::DirectResnapshot);
                    }
                    if publish(Some(snapshot)).is_break() {
                        return Err(Error::Protocol("direct MFT preview cancelled".into()));
                    }
                    shown = Some((generation, revision));
                }
            }
            for indexed in page.entries {
                let entry = indexed.entry;
                if entry.kind == EntryKind::Directory {
                    queue.push_back(entries.len());
                }
                if entry.kind == EntryKind::File {
                    progress.advance(1);
                }
                entries.push(entry);
                parents.push(parent_index);
            }
        }
    }
    // Snapshot construction builds its own identity index. Do not retain the
    // traversal set while calculating aggregates and freezing the result.
    drop(ids);
    cancellable(
        progress,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    )
    .await?;
    // On the CLI's current-thread runtime, give the stream reader a chance
    // to process already-ready frames before taking the pending updates.
    tokio::task::yield_now().await;
    if let Some(task) = stream.as_mut()
        && task.0.is_finished()
    {
        (&mut task.0).await.map_err(|error| {
            Error::Protocol(format!("direct MFT stream task failed: {error}"))
        })??;
        stream = None;
    }
    let updates = pending.lock().map_err(|_| Error::DirectResnapshot)?.take();
    apply_pending_updates(&mut entries, updates)?;
    let root_id = handle.id;
    let continuity = handle.continuity;
    let snapshot = run_snapshot_job(&mut stream, progress, move |cancel| {
        materialize(root_id, entries, parents, started, continuity, &cancel)
    })
    .await?;
    // Materializing a large tree can take time, too. Do not publish a view
    // whose generation was revoked while calculating its aggregates.
    cancellable(
        progress,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    )
    .await?;
    tokio::task::yield_now().await;
    if let Some(task) = stream.as_mut()
        && task.0.is_finished()
    {
        (&mut task.0).await.map_err(|error| {
            Error::Protocol(format!("direct MFT stream task failed: {error}"))
        })??;
    }
    // A newer observation after materialization cannot be represented by the
    // already-built snapshot. Return an explicit resnapshot error.
    ensure_no_pending_updates(&pending)?;
    check_loading_cancelled(progress)?;
    progress.finish();
    Ok(snapshot)
}

fn materialize(
    root: EntryId,
    mut entries: Vec<Entry>,
    parents: Vec<usize>,
    started: SystemTime,
    continuity: super::direct_mft::DirectContinuity,
    cancel: &AtomicBool,
) -> Result<Snapshot, Error> {
    check_cancelled(cancel)?;
    if parents.len() != entries.len() {
        return Err(Error::DirectResnapshot);
    }
    attribute_provisional_files(&mut entries, cancel)?;
    let mut totals = vec![(None::<u64>, None::<u64>); entries.len()];
    for (index, entry) in entries.iter_mut().enumerate() {
        if index % 1024 == 0 {
            check_cancelled(cancel)?;
        }
        if entry.kind != EntryKind::Directory {
            totals[index] = (
                partial(entry.subtree_bytes.apparent)?,
                partial(entry.subtree_bytes.allocated)?,
            );
        } else {
            entry.descendants = Counts::default();
        }
    }
    for index in (0..entries.len()).rev() {
        if index % 1024 == 0 {
            check_cancelled(cancel)?;
        }
        let parent_index = parents[index];
        if parent_index == usize::MAX
            && entries[index].id == root
            && entries[index].parent.is_none()
        {
            continue;
        }
        if parent_index >= index
            || entries[parent_index].kind != EntryKind::Directory
            || entries[index].parent != Some(entries[parent_index].id)
        {
            return Err(Error::DirectResnapshot);
        }
        let child_counts = entries[index].descendants;
        let child_kind = entries[index].kind;
        let parent_counts = &mut entries[parent_index].descendants;
        parent_counts.files = parent_counts
            .files
            .checked_add(child_counts.files)
            .and_then(|v| v.checked_add(u64::from(child_kind == EntryKind::File)))
            .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?;
        parent_counts.directories = parent_counts
            .directories
            .checked_add(child_counts.directories)
            .and_then(|v| v.checked_add(u64::from(child_kind == EntryKind::Directory)))
            .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?;
        let child = totals[index];
        let (parent_apparent, parent_allocated) = &mut totals[parent_index];
        for (parent, value) in [(parent_apparent, child.0), (parent_allocated, child.1)] {
            if let Some(value) = value {
                *parent = Some(
                    parent
                        .unwrap_or(0)
                        .checked_add(value)
                        .ok_or_else(|| Error::Protocol("direct MFT byte total overflow".into()))?,
                );
            }
        }
    }
    drop(parents);
    for (index, (entry, (apparent, allocated))) in entries.iter_mut().zip(totals).enumerate() {
        if index % 1024 == 0 {
            check_cancelled(cancel)?;
        }
        if entry.kind == EntryKind::Directory {
            entry.coverage = Coverage::Partial;
            entry.subtree_bytes = ByteSizes {
                apparent: apparent.map_or(Bytes::Unknown, Bytes::Partial),
                allocated: allocated.map_or(Bytes::Unknown, Bytes::Partial),
            };
        }
    }
    let now = SystemTime::now();
    let issues = if continuity == super::direct_mft::DirectContinuity::Fenced {
        Vec::new()
    } else {
        vec![crate::snapshot::ScanIssue {
            path: entries.first().ok_or(Error::DirectResnapshot)?.path.clone(),
            kind: std::io::ErrorKind::Unsupported,
            message: "Direct MFT data is provisional; notifications can be delayed or missed"
                .into(),
        }]
    };
    check_cancelled(cancel)?;
    let snapshot = Snapshot::new(
        root,
        entries,
        SnapshotTimes {
            started_at: started,
            finished_at: now,
            reference_at: now,
        },
        ByteAttribution::OncePerObject,
        issues,
    )
    .map_err(|error| Error::Protocol(format!("invalid direct MFT snapshot: {error}")))?;
    check_cancelled(cancel)?;
    Ok(snapshot)
}

// Once the complete requested tree has been read, its verified object IDs
// let us choose the same lexical hard-link owner as the local scanner. This
// does not prove that the live volume was stable; every amount stays partial.
fn attribute_provisional_files(entries: &mut [Entry], cancel: &AtomicBool) -> Result<(), Error> {
    check_cancelled(cancel)?;
    // Sort entry indices instead of retaining a map containing a full object
    // record for every file. The temporary storage is one usize per file and
    // is released before the snapshot's aggregate maps are built.
    let mut order: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            (entry.kind == EntryKind::File && entry.object.is_some()).then_some(index)
        })
        .collect();
    order.sort_unstable_by_key(|&index| {
        let id = entries[index].object.expect("selected object identity");
        (id.volume, id.file)
    });
    check_cancelled(cancel)?;
    let same_object = |left: &usize, right: &usize| entries[*left].object == entries[*right].object;
    // Validate every group before changing any entries. A conflicting later
    // group must not leave a partially attributed snapshot behind.
    for group in order.chunk_by(same_object) {
        check_cancelled(cancel)?;
        let first = &entries[group[0]];
        let known = |value| match value {
            Bytes::Known(value) | Bytes::Partial(value) => Some(value),
            Bytes::Unknown => None,
        };
        let mut apparent = known(first.observed_bytes.apparent);
        let mut allocated = known(first.observed_bytes.allocated);
        let mut modified = first.modified_at;
        let mut created = first.created_at;
        for (offset, &index) in group[1..].iter().enumerate() {
            if offset % 1024 == 0 {
                check_cancelled(cancel)?;
            }
            let entry = &entries[index];
            let next_apparent = known(entry.observed_bytes.apparent);
            let next_allocated = known(entry.observed_bytes.allocated);
            if matches!((apparent, next_apparent), (Some(a), Some(b)) if a != b)
                || matches!((allocated, next_allocated), (Some(a), Some(b)) if a != b)
                || matches!((modified, entry.modified_at), (Some(a), Some(b)) if a != b)
                || matches!((created, entry.created_at), (Some(a), Some(b)) if a != b)
            {
                return Err(Error::DirectResnapshot);
            }
            apparent = apparent.or(next_apparent);
            allocated = allocated.or(next_allocated);
            modified = modified.or(entry.modified_at);
            created = created.or(entry.created_at);
        }
    }
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    let partial = |value| match value {
        Bytes::Known(value) | Bytes::Partial(value) => Bytes::Partial(value),
        Bytes::Unknown => Bytes::Unknown,
    };
    let mut start = 0;
    while start < order.len() {
        check_cancelled(cancel)?;
        let first = order[start];
        let identity = entries[first].object;
        let bytes = entries[first].observed_bytes;
        let mut owner = first;
        let mut consistent = true;
        let mut end = start;
        while end < order.len() && entries[order[end]].object == identity {
            if end % 1024 == 0 {
                check_cancelled(cancel)?;
            }
            let index = order[end];
            consistent &= entries[index].observed_bytes == bytes;
            if entries[index].path < entries[owner].path {
                owner = index;
            }
            end += 1;
        }
        for (offset, &index) in order[start..end].iter().enumerate() {
            if offset % 1024 == 0 {
                check_cancelled(cancel)?;
            }
            entries[index].subtree_bytes = unknown;
        }
        if consistent {
            entries[owner].subtree_bytes = ByteSizes {
                apparent: partial(bytes.apparent),
                allocated: partial(bytes.allocated),
            };
        }
        start = end;
    }
    Ok(())
}

fn partial(value: Bytes) -> Result<Option<u64>, Error> {
    match value {
        Bytes::Partial(value) => Ok(Some(value)),
        Bytes::Unknown => Ok(None),
        Bytes::Known(_) => Err(Error::DirectResnapshot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshot_job_receives_invalidation_and_joins_cancelled_worker() {
        let progress = crate::loading::LoadingTracker::new(LoadingKind::LocalMftDirectory);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (exited, done) = tokio::sync::oneshot::channel();
        let mut stream = Some(StreamTask(tokio::spawn(async move {
            ready.await.unwrap();
            Err(Error::DirectResnapshot)
        })));
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_snapshot_job(&mut stream, &progress, move |cancel| {
                started.send(()).unwrap();
                while !cancel.load(Ordering::Acquire) {
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                exited.send(()).unwrap();
                Err::<(), _>(Error::Cancelled)
            }),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(Error::DirectResnapshot)));
        done.await.unwrap();
    }

    #[tokio::test]
    async fn dropping_snapshot_job_cancels_blocking_worker() {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (exited, done) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let progress = crate::loading::LoadingTracker::new(LoadingKind::LocalMftDirectory);
            run_snapshot_job(&mut None, &progress, move |cancel| {
                started.send(()).unwrap();
                while !cancel.load(Ordering::Acquire) {
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                exited.send(()).unwrap();
                Err::<(), _>(Error::Cancelled)
            })
            .await
        });
        ready.await.unwrap();
        task.abort();
        tokio::time::timeout(Duration::from_secs(2), done)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn requested_cancellation_joins_snapshot_worker_before_return() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let tracker = crate::loading::LoadingTracker::with_cancellation(
            LoadingKind::LocalMftDirectory,
            cancelled.clone(),
        );
        let exited = Arc::new(AtomicBool::new(false));
        let worker_exited = exited.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            run_snapshot_job(&mut None, &tracker, move |stop| {
                started.send(()).unwrap();
                while !stop.load(Ordering::Acquire) {
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                worker_exited.store(true, Ordering::Release);
                Err::<(), _>(Error::Cancelled)
            })
            .await
        });
        ready.await.unwrap();
        cancelled.store(true, Ordering::Release);
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(Error::Cancelled)));
        assert!(exited.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn finished_legacy_stream_does_not_cancel_snapshot_job() {
        let progress = crate::loading::LoadingTracker::new(LoadingKind::LocalMftDirectory);
        let (started, ready) = tokio::sync::oneshot::channel();
        let released = Arc::new(AtomicBool::new(false));
        let stream_released = released.clone();
        let mut stream = Some(StreamTask(tokio::spawn(async move {
            ready.await.unwrap();
            stream_released.store(true, Ordering::Release);
            Ok(())
        })));
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_snapshot_job(&mut stream, &progress, move |cancel| {
                started.send(()).unwrap();
                while !released.load(Ordering::Acquire) {
                    check_cancelled(&cancel)?;
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                Ok(7)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, 7);
    }

    #[test]
    fn hard_link_attribution_rejects_conflicting_later_timestamps() {
        let temporary = tempfile::tempdir().unwrap();
        let first = live_file(temporary.path(), 1, 1).entry;
        let mut second = first.clone();
        second.id = EntryId(3);
        second.path = temporary.path().join("second");
        second.modified_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        let mut third = second.clone();
        third.id = EntryId(4);
        third.path = temporary.path().join("third");
        third.modified_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2));
        assert!(matches!(
            attribute_provisional_files(&mut [first, second, third], &AtomicBool::new(false)),
            Err(Error::DirectResnapshot)
        ));
    }

    #[test]
    fn hard_link_attribution_detects_conflicts_after_an_unknown_size() {
        let temporary = tempfile::tempdir().unwrap();
        let mut first = live_file(temporary.path(), 1, 1).entry;
        first.observed_bytes.apparent = Bytes::Unknown;
        let mut second = first.clone();
        second.id = EntryId(3);
        second.path = temporary.path().join("second");
        second.observed_bytes.apparent = Bytes::Known(1);
        let mut third = second.clone();
        third.id = EntryId(4);
        third.path = temporary.path().join("third");
        third.observed_bytes.apparent = Bytes::Known(2);
        let mut entries = [first, second, third];
        let before = entries.clone();
        assert!(matches!(
            attribute_provisional_files(&mut entries, &AtomicBool::new(false)),
            Err(Error::DirectResnapshot)
        ));
        assert_eq!(entries, before);
    }

    #[test]
    fn hard_link_attribution_groups_interleaved_objects_by_volume_and_id() {
        let temporary = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for (id, volume, object, name, size) in [
            (2, 1, 7, "z", 10),
            (3, 2, 7, "b", 20),
            (4, 1, 7, "a", 10),
            (5, 2, 7, "c", 20),
        ] {
            let mut entry = live_file(temporary.path(), size, 1).entry;
            entry.id = EntryId(id);
            entry.path = temporary.path().join(name);
            entry.object = Some(crate::snapshot::ObjectId {
                volume,
                file: object,
            });
            entries.push(entry);
        }
        attribute_provisional_files(&mut entries, &AtomicBool::new(false)).unwrap();
        assert_eq!(entries[0].subtree_bytes.apparent, Bytes::Unknown);
        assert_eq!(entries[1].subtree_bytes.apparent, Bytes::Partial(20));
        assert_eq!(entries[2].subtree_bytes.apparent, Bytes::Partial(10));
        assert_eq!(entries[3].subtree_bytes.apparent, Bytes::Unknown);
    }

    #[tokio::test]
    async fn direct_snapshot_retries_only_changed_generations_with_reset_progress() {
        #[derive(Default)]
        struct Reporter(Mutex<Vec<LoadingProgress>>);
        impl LoadingReporter for Reporter {
            fn set_progress(&self, progress: LoadingProgress) {
                self.0.lock().unwrap().push(progress);
            }
            fn advance(&self, _: u64) {}
            fn finish(&self) {}
        }
        let reporter = Reporter::default();
        let mut attempts = 0;
        let result = retry_resnapshot(&reporter, Duration::ZERO, || {
            attempts += 1;
            std::future::ready(if attempts < 3 {
                Err(Error::DirectResnapshot)
            } else {
                Ok(attempts)
            })
        })
        .await;
        assert_eq!(result.unwrap(), 3);
        assert_eq!(
            *reporter.0.lock().unwrap(),
            vec![
                LoadingProgress {
                    kind: LoadingKind::RemoteMftDirectory,
                    completed: 0,
                    total: None,
                };
                2
            ]
        );

        attempts = 0;
        let result: Result<(), _> = retry_resnapshot(&reporter, Duration::ZERO, || {
            attempts += 1;
            std::future::ready(Err(Error::DirectResnapshot))
        })
        .await;
        assert!(matches!(result, Err(Error::DirectResnapshot)));
        assert_eq!(attempts, SNAPSHOT_ATTEMPTS);

        attempts = 0;
        let result: Result<(), _> = retry_resnapshot(&reporter, Duration::ZERO, || {
            attempts += 1;
            std::future::ready(Err(Error::DirectUnavailable))
        })
        .await;
        assert!(matches!(result, Err(Error::DirectUnavailable)));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn direct_loading_reports_startup_and_resets_for_directory_entries() {
        #[derive(Default)]
        struct Reporter(std::sync::Mutex<Vec<LoadingProgress>>);
        impl LoadingReporter for Reporter {
            fn set_progress(&self, progress: LoadingProgress) {
                self.0.lock().unwrap().push(progress);
            }
            fn advance(&self, _: u64) {}
            fn finish(&self) {}
        }
        let root = std::env::temp_dir().join("direct-loading");
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root,
            instance: "0123456789abcdef0123456789abcdef".into(),
            id: EntryId(1),
            continuity: super::super::direct_mft::DirectContinuity::Observed,
        };
        let mut attempts = 0;
        let reporter = Reporter::default();
        let ready = wait_for_directory(
            || {
                attempts += 1;
                std::future::ready(match attempts {
                    1 => Err(Error::DirectStarting {
                        entries_inspected: 7,
                    }),
                    2 => Err(Error::DirectStarting {
                        entries_inspected: 19,
                    }),
                    _ => Ok(Some(handle.clone())),
                })
            },
            &reporter,
        )
        .await
        .unwrap();
        assert_eq!(ready.id, handle.id);
        assert_eq!(
            *reporter.0.lock().unwrap(),
            vec![
                LoadingProgress {
                    kind: LoadingKind::RemoteMftRoot,
                    completed: 7,
                    total: None
                },
                LoadingProgress {
                    kind: LoadingKind::RemoteMftRoot,
                    completed: 19,
                    total: None
                },
                LoadingProgress {
                    kind: LoadingKind::RemoteMftDirectory,
                    completed: 0,
                    total: None
                },
            ]
        );
    }

    #[tokio::test]
    async fn direct_loading_preserves_startup_progress_on_failure() {
        use crate::loading::{LoadingSource, LoadingTracker};
        let tracker = LoadingTracker::new(LoadingKind::RemoteIndex);
        let mut attempts = 0;
        let result = wait_for_directory(
            || {
                attempts += 1;
                std::future::ready(if attempts == 1 {
                    Err(Error::DirectStarting {
                        entries_inspected: 7,
                    })
                } else {
                    Err(Error::DirectUnavailable)
                })
            },
            &tracker,
        )
        .await;
        assert!(matches!(result, Err(Error::DirectUnavailable)));
        assert_eq!(
            tracker.progress(),
            LoadingProgress {
                kind: LoadingKind::RemoteMftRoot,
                completed: 7,
                total: None,
            }
        );
    }

    #[tokio::test]
    async fn cancelled_direct_wait_drops_pending_request_without_retrying() {
        use crate::loading::LoadingTracker;
        let cancelled = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(LoadingTracker::with_cancellation(
            LoadingKind::RemoteMftRoot,
            cancelled.clone(),
        ));
        let dropped = Arc::new(AtomicBool::new(false));
        struct DropMarker(Arc<AtomicBool>);
        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let (started, ready) = tokio::sync::oneshot::channel();
        let marker = dropped.clone();
        let progress = tracker.clone();
        let job = tokio::spawn(async move {
            let mut started = Some(started);
            wait_for_directory(
                || {
                    let marker = marker.clone();
                    let started = started.take();
                    async move {
                        let _marker = DropMarker(marker);
                        if let Some(started) = started {
                            let _ = started.send(());
                        }
                        std::future::pending::<
                            Result<Option<super::super::DirectDirectoryHandle>, Error>,
                        >()
                        .await
                    }
                },
                progress.as_ref(),
            )
            .await
        });
        ready.await.unwrap();
        cancelled.store(true, Ordering::Release);
        let result = tokio::time::timeout(Duration::from_secs(1), job)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(Error::Cancelled)));
        assert!(dropped.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn cancelled_direct_visit_invalidates_its_observer() {
        use crate::loading::LoadingTracker;
        struct Observer(AtomicBool);
        impl DirectReadObserver for Observer {
            fn begin(&self, _: &super::super::DirectDirectoryHandle) -> Result<(), Error> {
                panic!("cancelled visit began")
            }
            fn page(&self, _: &[crate::index::IndexedEntry]) -> Result<(), Error> {
                panic!("cancelled visit read a page")
            }
            fn invalidate(&self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let cancelled = Arc::new(AtomicBool::new(true));
        let progress = LoadingTracker::with_cancellation(LoadingKind::LocalMftRoot, cancelled);
        let observer = Observer(AtomicBool::new(false));
        let client = Client::new("http://127.0.0.1:1", None, None).unwrap();
        let result = visit_existing_observed(&client, Path::new("/"), &progress, &observer).await;
        assert!(matches!(result, Err(Error::Cancelled)));
        assert!(observer.0.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn finished_discovery_keeps_monitoring_until_invalidation() {
        let temporary = tempfile::tempdir().unwrap();
        let pending = Arc::new(Mutex::new(PendingUpdates::new(temporary.path().to_owned())));
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let events = futures_util::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|event| (event, receiver))
        });
        let mut monitor = tokio::spawn(monitor_direct_events(events, pending.clone()));
        sender
            .send(Ok(DirectLiveEvent::Finished { sequence: 0 }))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut monitor)
                .await
                .is_err()
        );
        sender.send(Err(Error::DirectResnapshot)).await.unwrap();
        assert!(matches!(
            monitor.await.unwrap(),
            Err(Error::DirectResnapshot)
        ));

        let legacy = futures_util::stream::iter([
            Ok(DirectLiveEvent::Finished { sequence: 0 }),
            Err(Error::Disconnected),
        ]);
        assert!(monitor_direct_events(legacy, pending.clone()).await.is_ok());
        let premature = futures_util::stream::iter([Err(Error::Disconnected)]);
        assert!(matches!(
            monitor_direct_events(premature, pending).await,
            Err(Error::Disconnected)
        ));
    }

    fn live_file(root: &Path, size: u64, observed: u64) -> crate::index::IndexedEntry {
        use crate::api::direct_mft::{LinkIdentity, ObservedLink};
        ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "file".into(),
            },
            observation: crate::scan::Observation {
                path: root.join("file"),
                kind: EntryKind::File,
                object: Some(crate::snapshot::ObjectId { volume: 1, file: 2 }),
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(size),
                    allocated: Bytes::Known(size),
                },
                observed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(observed),
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[tokio::test]
    async fn completed_discovery_updates_are_applied_without_replaying_initial_events() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let pending = Arc::new(Mutex::new(PendingUpdates::new(root.to_owned())));
        let initial = live_file(root, 1, 1);
        let updated = live_file(root, 7, 2);
        let events = futures_util::stream::iter([
            Ok(DirectLiveEvent::Batch {
                sequence: 1,
                entries: vec![initial.clone()],
                directories: Vec::new(),
            }),
            Ok(DirectLiveEvent::Finished { sequence: 1 }),
            Ok(DirectLiveEvent::Batch {
                sequence: 2,
                entries: vec![updated.clone()],
                directories: Vec::new(),
            }),
            Err(Error::Disconnected),
        ]);
        monitor_direct_events(events, pending.clone())
            .await
            .unwrap();
        let mut entries = vec![
            entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
            initial.entry,
        ];
        apply_pending_updates(&mut entries, pending.lock().unwrap().take()).unwrap();
        assert_eq!(entries[1].observed_bytes.apparent, Bytes::Known(7));
        assert!(ensure_no_pending_updates(&pending).is_ok());
        pending
            .lock()
            .unwrap()
            .accept(vec![live_file(root, 8, 3)])
            .unwrap();
        assert!(matches!(
            ensure_no_pending_updates(&pending),
            Err(Error::DirectResnapshot)
        ));
        let snapshot = materialize(
            EntryId(1),
            entries,
            vec![usize::MAX, 0],
            SystemTime::now(),
            super::super::direct_mft::DirectContinuity::Observed,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));

        // A page observed after the event must not be replaced by an older
        // streamed observation.
        let newer_page = live_file(root, 9, 3);
        let mut entries = vec![
            entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
            newer_page.entry.clone(),
        ];
        let mut pending = PendingUpdates::new(root.to_owned());
        pending.accept(vec![updated]).unwrap();
        apply_pending_updates(&mut entries, pending.take()).unwrap();
        assert_eq!(entries[1], newer_page.entry);
    }

    #[test]
    fn pending_direct_updates_are_bounded_and_reject_ambiguous_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let first = live_file(root, 1, 1);
        let mut pending = PendingUpdates::new(root.to_owned());
        pending.max_entries = 1;
        for number in 1..=120 {
            pending
                .accept(vec![live_file(root, number, number)])
                .unwrap();
        }
        assert_eq!(pending.entries.len(), 1);
        let mut second = live_file(root, 2, 2);
        second.entry.id = EntryId(3);
        second.entry.path = root.join("other");
        assert!(matches!(
            pending.accept(vec![second]),
            Err(Error::DirectResnapshot)
        ));
        let mut changed = live_file(root, 2, 121);
        changed.entry.object.as_mut().unwrap().file += 1;
        assert!(matches!(
            pending.accept(vec![changed]),
            Err(Error::DirectResnapshot)
        ));
        let mut pending = PendingUpdates::new(root.to_owned());
        pending.max_bytes = 1;
        assert!(matches!(
            pending.accept(vec![first]),
            Err(Error::DirectResnapshot)
        ));
    }

    #[test]
    fn pending_updates_reject_missing_or_unverified_snapshot_entries() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let mut pending = PendingUpdates::new(root.to_owned());
        pending.accept(vec![live_file(root, 7, 2)]).unwrap();
        let mut missing = vec![entry(1, None, root, EntryKind::Directory, Bytes::Unknown)];
        assert!(matches!(
            apply_pending_updates(&mut missing, pending.take()),
            Err(Error::DirectResnapshot)
        ));

        let mut old = live_file(root, 1, 1);
        old.entry.object = None;
        let mut update = live_file(root, 7, 2);
        update.entry.object = None;
        pending.accept(vec![update]).unwrap();
        let mut entries = vec![
            entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
            old.entry,
        ];
        assert!(matches!(
            apply_pending_updates(&mut entries, pending.take()),
            Err(Error::DirectResnapshot)
        ));

        let mut old = live_file(root, 1, 2).entry;
        pending.accept(vec![live_file(root, 7, 2)]).unwrap();
        assert!(matches!(
            apply_pending_updates(std::slice::from_mut(&mut old), pending.take()),
            Err(Error::DirectResnapshot)
        ));
    }

    fn entry(id: u64, parent: Option<u64>, path: &Path, kind: EntryKind, size: Bytes) -> Entry {
        let bytes = ByteSizes {
            apparent: size,
            allocated: size,
        };
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: path.to_owned(),
            kind,
            object: None,
            observed_bytes: bytes,
            subtree_bytes: bytes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Partial,
            stale: false,
        }
    }

    #[test]
    fn bottom_up_totals_remain_partial_and_do_not_reuse_directory_counts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("dir");
        let mut child_dir = entry(2, Some(1), &dir, EntryKind::Directory, Bytes::Partial(99));
        child_dir.descendants.files = 99;
        let snapshot = materialize(
            EntryId(1),
            vec![
                entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
                child_dir,
                entry(
                    3,
                    Some(2),
                    &dir.join("a"),
                    EntryKind::File,
                    Bytes::Partial(7),
                ),
                entry(
                    4,
                    Some(2),
                    &dir.join("hardlink"),
                    EntryKind::File,
                    Bytes::Unknown,
                ),
            ],
            vec![usize::MAX, 0, 1, 1],
            SystemTime::now(),
            super::super::direct_mft::DirectContinuity::Observed,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(
            snapshot.root().descendants,
            Counts {
                files: 2,
                directories: 1
            }
        );
        assert_eq!(snapshot.entry(EntryId(2)).unwrap().descendants.files, 2);
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.issues().len(), 1);
    }

    #[test]
    fn rejects_out_of_order_parents_and_claimed_complete_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(
            materialize(
                EntryId(1),
                vec![
                    entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
                    entry(
                        3,
                        Some(2),
                        &root.join("d").join("f"),
                        EntryKind::File,
                        Bytes::Partial(1)
                    ),
                    entry(
                        2,
                        Some(1),
                        &root.join("d"),
                        EntryKind::Directory,
                        Bytes::Unknown
                    ),
                ],
                vec![usize::MAX, 2, 0],
                SystemTime::now(),
                super::super::direct_mft::DirectContinuity::Fenced,
                &AtomicBool::new(false),
            )
            .is_err()
        );
        assert!(
            materialize(
                EntryId(1),
                vec![
                    entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
                    entry(
                        2,
                        Some(1),
                        &root.join("f"),
                        EntryKind::File,
                        Bytes::Known(1)
                    ),
                ],
                vec![usize::MAX, 0],
                SystemTime::now(),
                super::super::direct_mft::DirectContinuity::Fenced,
                &AtomicBool::new(false),
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_mismatched_and_missing_parent_positions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let entries = vec![
            entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
            entry(
                2,
                Some(1),
                &root.join("a"),
                EntryKind::Directory,
                Bytes::Unknown,
            ),
            entry(
                3,
                Some(1),
                &root.join("b"),
                EntryKind::Directory,
                Bytes::Unknown,
            ),
            entry(
                4,
                Some(2),
                &root.join("a/file"),
                EntryKind::File,
                Bytes::Partial(1),
            ),
        ];
        for parents in [vec![usize::MAX, 0, 0, 2], vec![usize::MAX, 0, 0]] {
            assert!(matches!(
                materialize(
                    EntryId(1),
                    entries.clone(),
                    parents,
                    SystemTime::now(),
                    super::super::direct_mft::DirectContinuity::Observed,
                    &AtomicBool::new(false),
                ),
                Err(Error::DirectResnapshot)
            ));
        }
    }
}
