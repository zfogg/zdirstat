//! Bounded directory replays for the provisional direct-MFT map.
use std::{
    collections::HashMap,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use crate::{
    api::{
        self,
        direct_snapshot::DirectReadObserver,
        direct_traversal_stage::{DirectTraversalStage, DirectoryPass},
    },
    index::{self, IndexedEntry},
    loading::{LoadingKind, LoadingProgress, LoadingProgressReporter, LoadingReporter},
    map::{
        LayoutRect, LayoutRequest, MapDirectorySource, PagedTreeLayout, SourceDirectory,
        StagedTreeLimits, Treemap,
    },
    snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryKind},
};

use super::direct_totals::DirectReadTotals;

fn index_error(error: api::Error) -> index::Error {
    let kind = match &error {
        api::Error::Cancelled => io::ErrorKind::Interrupted,
        api::Error::Transport(error) => error.kind(),
        _ => io::ErrorKind::Other,
    };
    index::Error::Scan(io::Error::new(kind, error))
}

/// A replay is complete only if it visits every page and verifies the source
/// generation before and after the read. Implementations must run off the UI thread.
trait DirectoryReplay {
    fn visit(
        &self,
        handle: &api::DirectDirectoryHandle,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error>;
}

struct ClientReplay<'a> {
    client: &'a api::Client,
    runtime: &'a tokio::runtime::Runtime,
}

async fn cancellable<T>(
    cancel: &dyn Fn() -> bool,
    future: impl Future<Output = Result<T, api::Error>>,
) -> Result<T, api::Error> {
    tokio::pin!(future);
    loop {
        if cancel() {
            return Err(api::Error::Cancelled);
        }
        tokio::select! {
            result = &mut future => {
                if cancel() { return Err(api::Error::Cancelled); }
                return result;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

async fn event_or_preview_deadline<T>(
    event: impl Future<Output = Result<T, api::Error>>,
    delay: Option<Duration>,
) -> Result<Option<T>, api::Error> {
    if let Some(delay) = delay {
        tokio::select! {
            biased;
            event = event => event.map(Some),
            _ = tokio::time::sleep(delay) => Ok(None),
        }
    } else {
        event.await.map(Some)
    }
}

impl DirectoryReplay for ClientReplay<'_> {
    fn visit(
        &self,
        handle: &api::DirectDirectoryHandle,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(index::Error::Invalid(
                "direct map replay must run outside an async runtime",
            ));
        }
        self.runtime.block_on(async {
            cancellable(
                cancel,
                self.client
                    .verify_direct_mft_root(&handle.root, &handle.instance),
            )
            .await
            .map_err(index_error)?;
            let mut pager = api::DirectDirectoryPager::new(
                handle.root.clone(),
                Some(directory.entry.id),
                Some(handle.instance.clone()),
                256,
            )
            .map_err(index_error)?;
            while let Some(page) = cancellable(cancel, pager.next_page(self.client))
                .await
                .map_err(index_error)?
            {
                for entry in page.entries {
                    if cancel() {
                        return Err(index_error(api::Error::Cancelled));
                    }
                    visit(entry)?;
                }
            }
            cancellable(
                cancel,
                self.client
                    .verify_direct_mft_root(&handle.root, &handle.instance),
            )
            .await
            .map_err(index_error)?;
            Ok(())
        })
    }
}

struct DirectMapSource<'a, R> {
    totals: &'a DirectReadTotals,
    handle: api::DirectDirectoryHandle,
    generation: (u64, u64),
    replay: R,
}

impl<'a> DirectMapSource<'a, ClientReplay<'a>> {
    fn new(
        totals: &'a DirectReadTotals,
        handle: api::DirectDirectoryHandle,
        client: &'a api::Client,
        runtime: &'a tokio::runtime::Runtime,
    ) -> Result<Self, api::Error> {
        let generation = totals.settled_generation()?;
        totals.stage_for_generation(&handle, generation)?;
        Ok(Self {
            totals,
            handle,
            generation,
            replay: ClientReplay { client, runtime },
        })
    }
}

impl<R: DirectoryReplay> MapDirectorySource for DirectMapSource<'_, R> {
    fn visit_children(
        &self,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error> {
        if directory.entry.kind != EntryKind::Directory {
            return Err(index::Error::Invalid(
                "direct map source requires a directory",
            ));
        }
        let projected = self
            .totals
            .project_settled_entry(directory, self.generation, cancel)
            .map_err(index_error)?;
        if projected != *directory {
            return Err(index_error(api::Error::DirectResnapshot));
        }
        let stage = self
            .totals
            .stage_for_generation(&self.handle, self.generation)
            .map_err(index_error)?;
        let mut pass =
            DirectoryPass::begin(stage, directory.entry.id, directory.entry.path.clone())
                .map_err(index_error)?;
        self.replay
            .visit(&self.handle, directory, cancel, &mut |raw| {
                pass.record(&raw.entry, cancel).map_err(index_error)?;
                let entry = self
                    .totals
                    .project_settled_entry(&raw, self.generation, cancel)
                    .map_err(index_error)?;
                visit(entry)
            })?;
        pass.finish(cancel).map_err(index_error)?;
        self.totals
            .stage_for_generation(&self.handle, self.generation)
            .map_err(index_error)?;
        Ok(())
    }
}

/// Limits and geometry for a direct-MFT map.
pub struct DirectMapOptions {
    pub metric: ByteMetric,
    pub bounds: LayoutRect,
    pub limits: StagedTreeLimits,
}

struct MapProgress<'a> {
    reporter: &'a dyn LoadingReporter,
    local: bool,
}
impl LoadingReporter for MapProgress<'_> {
    fn is_cancelled(&self) -> bool {
        self.reporter.is_cancelled()
    }
    fn set_progress(&self, mut progress: LoadingProgress) {
        if self.local {
            progress.kind = match progress.kind {
                LoadingKind::RemoteMftRoot => LoadingKind::LocalMftRoot,
                LoadingKind::RemoteMftDirectory => LoadingKind::LocalMftDirectory,
                other => other,
            };
        }
        self.reporter.set_progress(progress);
    }
    fn set_total(&self, total: u64) {
        self.reporter.set_total(total);
    }
    fn advance(&self, count: u64) {
        self.reporter.advance(count);
    }
    // Traversal finishing does not mean layout has finished.
    fn finish(&self) {}
}

/// Build a provisional map from direct MFT pages without a full snapshot.
/// Remote clients use an anonymous, 256 MiB bounded SQLite staging database.
/// This must run outside a Tokio runtime and does not assert live-volume continuity.
pub fn layout_direct_existing(
    client: &api::Client,
    requested: &Path,
    treemap: &Treemap,
    options: DirectMapOptions,
    progress: &dyn LoadingReporter,
) -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
    layout_direct_generation(client, requested, treemap, options, progress, None)
}

struct ExpectedGeneration {
    root: PathBuf,
    instance: String,
}

fn layout_direct_generation(
    client: &api::Client,
    requested: &Path,
    treemap: &Treemap,
    options: DirectMapOptions,
    progress: &dyn LoadingReporter,
    expected: Option<&ExpectedGeneration>,
) -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("direct map must run outside an async runtime".into());
    }
    let local = client.direct_stage_directory().is_some();
    let reporter = MapProgress {
        reporter: progress,
        local,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let handle = runtime.block_on(api::direct_snapshot::wait_for_directory(
        || client.resolve_direct_mft_directory(requested, 1_000_000),
        &reporter,
    ))?;
    if expected.is_some_and(|expected| {
        expected.root != handle.root || expected.instance != handle.instance
    }) {
        return Err(Box::new(api::Error::DirectResnapshot));
    }
    let totals = DirectReadTotals::with_hardlink_settlement(&handle);
    runtime
        .block_on(api::direct_snapshot::visit_existing_observed(
            client, requested, &reporter, &totals,
        ))
        .map_err(|error| match error {
            api::Error::Transport(ref source)
                if !local && source.kind() == io::ErrorKind::StorageFull =>
            {
                api::Error::Protocol(
                    "remote direct MFT staging exceeded its 256 MiB database limit".into(),
                )
            }
            other => other,
        })?;
    let generation = totals.settled_generation()?;
    let raw_root = provisional_root(&handle);
    let cancel = || progress.is_cancelled();
    let root = totals.project_settled_entry(&raw_root, generation, &cancel)?;
    let source = DirectMapSource::new(&totals, handle.clone(), client, &runtime)?;
    let layout = treemap
        .layout_source_tree(
            SourceDirectory {
                directory: root,
                reference_at: SystemTime::now(),
                source: &source,
                max_children: options.limits.max_children,
            },
            LayoutRequest {
                root: handle.id,
                metric: options.metric,
                bounds: options.bounds,
            },
            options.limits.max_retained,
            &cancel,
        )
        .map_err(|error| match error {
            index::Error::Scan(ref source)
                if !local && source.kind() == io::ErrorKind::StorageFull =>
            {
                index::Error::Invalid(
                    "remote direct MFT staging exceeded its 256 MiB database limit",
                )
            }
            other => other,
        })?;
    runtime.block_on(cancellable(
        &cancel,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    ))?;
    totals.stage_for_generation(&handle, generation)?;
    progress.finish();
    Ok(layout)
}

fn provisional_root(handle: &api::DirectDirectoryHandle) -> IndexedEntry {
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    IndexedEntry {
        entry: Entry {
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
        },
        links: None,
        direct_coverage: Coverage::Partial,
        newest_file_mtime: None,
        earliest_file_birth: None,
    }
}

struct FenceProgress<'a> {
    reporter: &'a dyn LoadingProgressReporter,
    invalid: &'a AtomicBool,
}
impl LoadingReporter for FenceProgress<'_> {
    fn is_cancelled(&self) -> bool {
        self.reporter.is_cancelled() || self.invalid.load(Ordering::Acquire)
    }
    fn set_progress(&self, progress: LoadingProgress) {
        self.reporter.set_progress(progress);
    }
    fn set_total(&self, total: u64) {
        self.reporter.set_total(total);
    }
    fn advance(&self, count: u64) {
        self.reporter.advance(count);
    }
    fn finish(&self) {}
}

fn fresh_stage_error(error: api::Error) -> api::Error {
    match error {
        api::Error::Transport(ref source) if source.kind() == io::ErrorKind::StorageFull => {
            api::Error::Protocol(
                "fresh direct MFT staging exceeded its 256 MiB database limit".into(),
            )
        }
        other => other,
    }
}

struct FreshStream {
    stage: Arc<Mutex<DirectTraversalStage>>,
    totals: DirectReadTotals,
    scope: PathBuf,
    files: u64,
    position: usize,
}

impl FreshStream {
    fn new(handle: &api::DirectDirectoryHandle, scope: PathBuf) -> Result<Self, api::Error> {
        let stage = Arc::new(Mutex::new(
            DirectTraversalStage::new_memory(
                handle.id,
                &handle.path,
                api::direct_snapshot::MAX_REMOTE_STAGE_BYTES,
            )
            .map_err(fresh_stage_error)?,
        ));
        let totals = DirectReadTotals::with_hardlink_settlement(handle);
        totals.begin(handle)?;
        totals.attach_stage(stage.clone())?;
        Ok(Self {
            stage,
            totals,
            scope,
            files: 0,
            position: 1,
        })
    }

    fn ingest(
        &mut self,
        entries: &[IndexedEntry],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), api::Error> {
        let mut start = 0;
        while start < entries.len() {
            if cancelled() {
                return Err(api::Error::Cancelled);
            }
            let parent = entries[start]
                .entry
                .parent
                .ok_or(api::Error::DirectResnapshot)?;
            let parent_path = entries[start]
                .entry
                .path
                .parent()
                .ok_or(api::Error::DirectResnapshot)?;
            let mut end = start + 1;
            while end < entries.len()
                && end - start < api::MAX_QUERY_PAGE as usize
                && entries[end].entry.parent == Some(parent)
            {
                if entries[end].entry.path.parent() != Some(parent_path) {
                    return Err(api::Error::DirectResnapshot);
                }
                end += 1;
            }
            {
                let mut stage = self
                    .stage
                    .lock()
                    .map_err(|_| api::Error::DirectResnapshot)?;
                stage.verify_directory_path(parent, parent_path)?;
                stage
                    .append(parent, &entries[start..end], self.position)
                    .map_err(fresh_stage_error)?;
            }
            self.totals
                .page(&entries[start..end])
                .map_err(fresh_stage_error)?;
            for indexed in &entries[start..end] {
                if indexed.entry.kind == EntryKind::File
                    && indexed.entry.path.starts_with(&self.scope)
                {
                    self.files = self
                        .files
                        .checked_add(1)
                        .ok_or(api::Error::DirectResnapshot)?;
                }
            }
            self.position = self
                .position
                .checked_add(end - start)
                .ok_or(api::Error::DirectResnapshot)?;
            start = end;
        }
        Ok(())
    }
}

struct FreshSelection {
    service: api::DirectDirectoryHandle,
    scope: PathBuf,
    ancestors: HashMap<PathBuf, crate::snapshot::EntryId>,
    handle: Option<api::DirectDirectoryHandle>,
    stream: Option<FreshStream>,
}

impl FreshSelection {
    fn new(service: api::DirectDirectoryHandle, scope: PathBuf) -> Result<Self, api::Error> {
        if service.id.0 != 1
            || service.path != service.root
            || !service.root.is_absolute()
            || !scope.starts_with(&service.root)
            || scope
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(api::Error::DirectResnapshot);
        }
        let handle = (scope == service.root).then(|| service.clone());
        let stream = handle
            .as_ref()
            .map(|handle| FreshStream::new(handle, scope.clone()))
            .transpose()?;
        let ancestors = HashMap::from([(service.root.clone(), service.id)]);
        Ok(Self {
            service,
            scope,
            ancestors,
            handle,
            stream,
        })
    }

    fn ingest(
        &mut self,
        entries: Vec<IndexedEntry>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<IndexedEntry>), api::Error> {
        let mut scoped = Vec::new();
        for indexed in entries {
            if indexed.entry.path != self.service.root
                && self.scope.starts_with(&indexed.entry.path)
            {
                let parent_path = indexed
                    .entry
                    .path
                    .parent()
                    .ok_or(api::Error::DirectResnapshot)?;
                let expected_parent = self
                    .ancestors
                    .get(parent_path)
                    .copied()
                    .ok_or(api::Error::DirectResnapshot)?;
                if indexed.entry.kind != EntryKind::Directory
                    || indexed.entry.parent != Some(expected_parent)
                    || indexed.entry.id == expected_parent
                    || indexed.entry.stale
                    || indexed.entry.coverage == Coverage::Complete
                    || indexed.direct_coverage == Coverage::Complete
                    || self.ancestors.values().any(|id| *id == indexed.entry.id)
                    || self
                        .ancestors
                        .insert(indexed.entry.path.clone(), indexed.entry.id)
                        .is_some()
                {
                    return Err(api::Error::DirectResnapshot);
                }
            }
            if indexed.entry.path == self.scope {
                if self.handle.is_some() || indexed.entry.kind != EntryKind::Directory {
                    return Err(api::Error::DirectResnapshot);
                }
                let selected = api::DirectDirectoryHandle {
                    root: self.service.root.clone(),
                    path: self.scope.clone(),
                    id: indexed.entry.id,
                    instance: self.service.instance.clone(),
                    continuity: self.service.continuity,
                };
                self.stream = Some(FreshStream::new(&selected, self.scope.clone())?);
                self.handle = Some(selected);
            } else if indexed.entry.path.starts_with(&self.scope) {
                if self.stream.is_none() {
                    return Err(api::Error::DirectResnapshot);
                }
                scoped.push(indexed);
            }
        }
        if let Some(stream) = &mut self.stream {
            stream.ingest(&scoped, cancelled)?;
        }
        Ok((
            self.stream.as_ref().map_or(0, |stream| stream.files),
            scoped,
        ))
    }

    fn finish(self) -> Result<(api::DirectDirectoryHandle, FreshStream), api::Error> {
        Ok((
            self.handle.ok_or(api::Error::DirectUnavailable)?,
            self.stream.ok_or(api::Error::DirectUnavailable)?,
        ))
    }
}

/// Restart a direct source and render only its newly admitted generation.
/// This does not publish preview frames; callers that need an animated map
/// during discovery should use a streaming preview instead.
pub fn layout_direct_fresh(
    client: &api::Client,
    requested: &Path,
    treemap: &Treemap,
    options: DirectMapOptions,
    progress: &dyn LoadingProgressReporter,
) -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
    layout_direct_fresh_inner(
        client,
        requested,
        treemap,
        options,
        progress,
        None,
        FreshPreviewBounds::default(),
    )
}

#[derive(Clone, Copy)]
struct FreshPreviewBounds {
    entries: usize,
    path_bytes: usize,
    layout: Option<crate::map::LayoutRect>,
}

impl Default for FreshPreviewBounds {
    fn default() -> Self {
        Self {
            entries: api::direct_preview::MAX_PREVIEW_ENTRIES,
            path_bytes: api::direct_preview::MAX_PREVIEW_PATH_BYTES,
            layout: None,
        }
    }
}

/// Render provisional snapshots while collecting one fresh generation, then
/// use that same generation for the bounded paged result.
pub enum FreshPreviewFrame {
    Snapshot(crate::snapshot::Snapshot),
    Paged(PagedTreeLayout),
}

pub fn layout_direct_fresh_with_preview(
    client: &api::Client,
    requested: &Path,
    treemap: &Treemap,
    options: DirectMapOptions,
    progress: &dyn LoadingProgressReporter,
    preview_layout: crate::map::LayoutRect,
    publish: &mut dyn FnMut(Option<FreshPreviewFrame>) -> std::ops::ControlFlow<()>,
) -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
    let result = layout_direct_fresh_inner(
        client,
        requested,
        treemap,
        options,
        progress,
        Some(&mut *publish),
        FreshPreviewBounds {
            layout: Some(preview_layout),
            ..FreshPreviewBounds::default()
        },
    );
    if result.is_err() {
        let _ = publish(None);
    }
    result
}

fn layout_direct_fresh_inner(
    client: &api::Client,
    requested: &Path,
    treemap: &Treemap,
    options: DirectMapOptions,
    progress: &dyn LoadingProgressReporter,
    mut publish: Option<&mut dyn FnMut(Option<FreshPreviewFrame>) -> std::ops::ControlFlow<()>>,
    preview_bounds: FreshPreviewBounds,
) -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
    use crate::flow::{InputFlowThrottle, TimedGate};
    use api::{direct_live::DirectLiveEvent, direct_mft::DirectContinuity};
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("direct map must run outside an async runtime".into());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let user_cancelled = || progress.is_cancelled();
    let (root, scope, mut stream) = runtime.block_on(cancellable(
        &user_cancelled,
        client.start_fresh_direct_mft(requested, progress, user_cancelled),
    ))?;
    if stream.continuity() == DirectContinuity::Unknown {
        return Err(Box::new(api::Error::DirectUnavailable));
    }
    let service_handle = api::DirectDirectoryHandle {
        root: root.clone(),
        path: root.clone(),
        id: crate::snapshot::EntryId(1),
        instance: stream.instance().to_owned(),
        continuity: stream.continuity(),
    };
    let mut selection = FreshSelection::new(service_handle, scope.clone())?;
    let preview_enabled = publish.is_some();
    let mut preview = None;
    let mut preview_gate = TimedGate::new(
        std::time::Duration::from_millis(500),
        std::time::Instant::now(),
    );
    let mut paged_preview = false;
    loop {
        let delay = preview_gate.delay(std::time::Instant::now());
        let event = runtime.block_on(cancellable(
            &user_cancelled,
            event_or_preview_deadline(stream.recv(), delay),
        ))?;
        match event {
            Some(DirectLiveEvent::Batch { entries, .. }) => {
                let (files, scoped) = selection.ingest(entries, &user_cancelled)?;
                let mut started_preview = false;
                if preview_enabled
                    && preview.is_none()
                    && let Some(handle) = &selection.handle
                {
                    preview = Some(api::direct_preview::DirectPreview::new_at(
                        scope.clone(),
                        scope.clone(),
                        handle.id,
                    )?);
                    started_preview = true;
                }
                if let Some(current) = preview.as_mut() {
                    // Directory progress is advisory; totals are derived from
                    // scoped observations, never from siblings outside scope.
                    current.ingest(&scoped, &[])?;
                    if started_preview || !scoped.is_empty() {
                        preview_gate.changed();
                    }
                }
                progress.report(LoadingProgress {
                    kind: LoadingKind::Files,
                    completed: files,
                    total: None,
                });
            }
            Some(DirectLiveEvent::Finished { .. }) => break,
            Some(DirectLiveEvent::Invalidated { .. }) => {
                return Err(Box::new(api::Error::DirectResnapshot));
            }
            None => {}
        }
        if let Some(current) = preview.as_mut()
            && preview_gate.take_ready(std::time::Instant::now())
        {
            let snapshot = if paged_preview {
                None
            } else {
                Some(current.snapshot_bounded(preview_bounds.entries, preview_bounds.path_bytes))
            };
            match snapshot {
                None => {}
                Some(Ok(snapshot)) => {
                    runtime.block_on(cancellable(
                        &user_cancelled,
                        client.verify_direct_mft_root(&root, stream.instance()),
                    ))?;
                    if publish.as_mut().is_some_and(|callback| {
                        callback(Some(FreshPreviewFrame::Snapshot(snapshot))).is_break()
                    }) {
                        return Err(Box::new(api::Error::Cancelled));
                    }
                }
                Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => {}
                Some(Err(error)) => match api::direct_preview::preview_error(error) {
                    api::Error::DirectSnapshotLimit => {
                        paged_preview = true;
                    }
                    error => return Err(Box::new(error)),
                },
            }
            if paged_preview && current.publish()? {
                let source = index::source::LocalIndexSource {
                    database: current.database(),
                    requested: current.scope().to_owned(),
                };
                let (read, root_path, entry) = source.open_pinned(&user_cancelled)?;
                let projection = treemap.layout_streamed_tree(
                    read,
                    root_path,
                    LayoutRequest {
                        root: entry.entry.id,
                        metric: options.metric,
                        bounds: preview_bounds.layout.unwrap_or(options.bounds),
                    },
                    options.limits,
                    &user_cancelled,
                )?;
                runtime.block_on(cancellable(
                    &user_cancelled,
                    client.verify_direct_mft_root(&root, stream.instance()),
                ))?;
                if publish.as_mut().is_some_and(|callback| {
                    callback(Some(FreshPreviewFrame::Paged(projection))).is_break()
                }) {
                    return Err(Box::new(api::Error::Cancelled));
                }
            }
        }
    }
    let (handle, fresh) = selection.finish()?;
    let resolved = runtime
        .block_on(cancellable(
            &user_cancelled,
            client.resolve_direct_mft_directory(&scope, 1_000_000),
        ))?
        .ok_or(api::Error::DirectResnapshot)?;
    if resolved.root != handle.root
        || resolved.path != handle.path
        || resolved.id != handle.id
        || resolved.instance != handle.instance
        || resolved.continuity != handle.continuity
    {
        return Err(Box::new(api::Error::DirectResnapshot));
    }
    progress.report(LoadingProgress {
        kind: LoadingKind::Files,
        completed: fresh.files,
        total: Some(fresh.files),
    });
    runtime.block_on(cancellable(
        &user_cancelled,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    ))?;

    let invalid = Arc::new(AtomicBool::new(false));
    let invalidate = invalid.clone();
    let (stop, mut shutdown) = tokio::sync::oneshot::channel();
    let monitor = runtime.spawn(async move {
        tokio::select! {
            biased;
            event = stream.recv() => {
                if !matches!(event, Err(api::Error::Disconnected)) {
                    invalidate.store(true, Ordering::Release);
                }
            }
            _ = &mut shutdown => {}
        }
    });
    let fenced = FenceProgress {
        reporter: progress,
        invalid: &invalid,
    };
    let result = (|| -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
        while !fresh.totals.finish_batch(256).map_err(fresh_stage_error)? {
            if fenced.is_cancelled() {
                return Err(Box::new(api::Error::Cancelled));
            }
            std::thread::yield_now();
        }
        let generation = fresh.totals.settled_generation()?;
        let raw_root = provisional_root(&handle);
        let cancel = || fenced.is_cancelled();
        let root = fresh
            .totals
            .project_settled_entry(&raw_root, generation, &cancel)?;
        let source = DirectMapSource::new(&fresh.totals, handle.clone(), client, &runtime)?;
        let layout = treemap
            .layout_source_tree(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: options.limits.max_children,
                },
                LayoutRequest {
                    root: root.entry.id,
                    metric: options.metric,
                    bounds: options.bounds,
                },
                options.limits.max_retained,
                &cancel,
            )
            .map_err(|error| match error {
                index::Error::Scan(ref source) if source.kind() == io::ErrorKind::StorageFull => {
                    index::Error::Invalid(
                        "fresh direct MFT staging exceeded its 256 MiB database limit",
                    )
                }
                other => other,
            })?;
        runtime.block_on(cancellable(
            &cancel,
            client.verify_direct_mft_root(&handle.root, &handle.instance),
        ))?;
        fresh.totals.stage_for_generation(&handle, generation)?;
        Ok(layout)
    })();
    runtime.block_on(async {
        tokio::task::yield_now().await;
    });
    let _ = stop.send(());
    let joined = runtime.block_on(monitor);
    if invalid.load(Ordering::Acquire) {
        return Err(Box::new(api::Error::DirectResnapshot));
    }
    joined.map_err(|error| api::Error::Protocol(format!("direct MFT monitor failed: {error}")))?;
    let layout = result?;
    progress.finish();
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{
            direct_mft::{DirectContinuity, LinkIdentity, ObservedLink},
            direct_snapshot::DirectReadObserver,
        },
        map::{LayoutRect, LayoutRequest, SourceDirectory, Treemap},
        snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId},
    };
    use std::{
        cell::Cell,
        sync::{Arc, Mutex},
        time::SystemTime,
    };

    #[tokio::test]
    async fn preview_deadline_fires_when_the_stream_is_idle_and_prioritizes_ready_events() {
        let idle = std::future::pending::<Result<u8, api::Error>>();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(1),
                event_or_preview_deadline(idle, Some(Duration::from_millis(5)))
            )
            .await
            .unwrap()
            .unwrap(),
            None
        );
        let ready = std::future::ready(Ok::<_, api::Error>(7));
        assert_eq!(
            event_or_preview_deadline(ready, Some(Duration::ZERO))
                .await
                .unwrap(),
            Some(7)
        );
        let invalidated = std::future::ready(Err::<u8, _>(api::Error::DirectResnapshot));
        assert!(matches!(
            event_or_preview_deadline(invalidated, Some(Duration::ZERO)).await,
            Err(api::Error::DirectResnapshot)
        ));
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            signal.store(true, Ordering::Release);
        });
        let waiting =
            event_or_preview_deadline(std::future::pending::<Result<u8, api::Error>>(), None);
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_secs(1),
                cancellable(&|| cancelled.load(Ordering::Acquire), waiting)
            )
            .await
            .unwrap(),
            Err(api::Error::Cancelled)
        ));
    }

    struct FakeReplay {
        items: Vec<IndexedEntry>,
        calls: Cell<usize>,
        omit_second: bool,
    }
    impl DirectoryReplay for FakeReplay {
        fn visit(
            &self,
            _: &api::DirectDirectoryHandle,
            _: &IndexedEntry,
            _: &dyn Fn() -> bool,
            visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
        ) -> Result<(), index::Error> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            for item in self.items.iter().take(if self.omit_second && call == 1 {
                0
            } else {
                self.items.len()
            }) {
                visit(item.clone())?;
            }
            Ok(())
        }
    }

    #[test]
    fn fresh_stream_rejects_old_or_unseen_page_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            id: EntryId(1),
            instance: "0123456789abcdef0123456789abcdef".into(),
            continuity: DirectContinuity::Observed,
        };
        let make = |id, name: &str| {
            ObservedLink {
                id,
                parent_id: 1,
                link: LinkIdentity {
                    parent: 1,
                    reference: id,
                    name: name.into(),
                },
                observation: crate::scan::Observation {
                    path: root.join(name),
                    kind: EntryKind::File,
                    object: None,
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
            .into_provisional_indexed()
        };
        let fresh_entry = make(2, "fresh");
        let mut fresh = FreshStream::new(&handle, root.clone()).unwrap();
        fresh
            .ingest(std::slice::from_ref(&fresh_entry), &|| false)
            .unwrap();
        assert_eq!(fresh.files, 1);
        assert!(fresh.totals.finish_batch(256).unwrap());
        let generation = fresh.totals.settled_generation().unwrap();
        let root_entry = fresh
            .totals
            .project_settled_entry(&provisional_root(&handle), generation, &|| false)
            .unwrap();
        let source = DirectMapSource {
            totals: &fresh.totals,
            handle: handle.clone(),
            generation,
            replay: FakeReplay {
                items: vec![fresh_entry.clone()],
                calls: Cell::new(0),
                omit_second: false,
            },
        };
        let mut names = Vec::new();
        source
            .visit_children(&root_entry, &|| false, &mut |row| {
                names.push(row.entry.path);
                Ok(())
            })
            .unwrap();
        assert_eq!(names, vec![root.join("fresh")]);
        for stale in [make(2, "old"), make(3, "unseen")] {
            let source = DirectMapSource {
                totals: &fresh.totals,
                handle: handle.clone(),
                generation,
                replay: FakeReplay {
                    items: vec![stale],
                    calls: Cell::new(0),
                    omit_second: false,
                },
            };
            assert!(
                source
                    .visit_children(&root_entry, &|| false, &mut |_| Ok(()))
                    .is_err()
            );
        }
        assert!(matches!(
            fresh.ingest(&[fresh_entry], &|| false),
            Err(api::Error::DirectResnapshot)
        ));
    }

    #[test]
    fn fresh_selection_stages_only_the_requested_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let scope = root.join("selected");
        let service = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            id: EntryId(1),
            instance: "0123456789abcdef0123456789abcdef".into(),
            continuity: DirectContinuity::Observed,
        };
        let make = |id, parent, path: PathBuf, kind, links| {
            ObservedLink {
                id,
                parent_id: parent,
                link: LinkIdentity {
                    parent,
                    reference: id,
                    name: path.file_name().unwrap().to_owned(),
                },
                observation: crate::scan::Observation {
                    path,
                    kind,
                    object: Some(crate::snapshot::ObjectId {
                        volume: 1,
                        file: if kind == EntryKind::File {
                            42
                        } else {
                            id.into()
                        },
                    }),
                    links,
                    bytes: ByteSizes {
                        apparent: Bytes::Known(7),
                        allocated: Bytes::Known(8),
                    },
                    observed_at: SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                },
            }
            .into_provisional_indexed()
        };
        let outside = make(3, 1, root.join("outside"), EntryKind::File, Some(2));
        let directory = make(2, 1, scope.clone(), EntryKind::Directory, Some(1));
        let inside = make(4, 2, scope.join("inside"), EntryKind::File, Some(2));
        let mut missing_parent = FreshSelection::new(service.clone(), scope.clone()).unwrap();
        assert!(matches!(
            missing_parent.ingest(vec![inside.clone()], &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        let mut forged_parent = FreshSelection::new(service.clone(), scope.clone()).unwrap();
        let mut forged_directory = directory.clone();
        forged_directory.entry.parent = Some(EntryId(99));
        assert!(matches!(
            forged_parent.ingest(vec![forged_directory], &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        let mut selection = FreshSelection::new(service, scope.clone()).unwrap();
        let (files, scoped) = selection
            .ingest(vec![outside.clone(), directory, inside], &|| false)
            .unwrap();
        assert_eq!(files, 1);
        let (handle, fresh) = selection.finish().unwrap();
        assert_eq!(handle.id, EntryId(2));
        let mut preview =
            api::direct_preview::DirectPreview::new_at(scope.clone(), scope.clone(), handle.id)
                .unwrap();
        preview.ingest(&scoped, &[]).unwrap();
        let provisional = preview.snapshot().unwrap();
        assert_eq!(
            provisional
                .entries()
                .filter(|entry| entry.kind == EntryKind::File)
                .count(),
            1
        );
        assert!(
            provisional
                .entries()
                .all(|entry| entry.path.starts_with(&scope))
        );
        assert_eq!(provisional.root().subtree_bytes.apparent, Bytes::Partial(7));
        use crate::map::MapLayout;
        let metrics = crate::map::TerminalMetrics::default();
        let clip = crate::map::CellRect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 34,
        };
        let layout = metrics
            .treemap()
            .layout(
                &provisional,
                LayoutRequest {
                    root: provisional.root().id,
                    metric: ByteMetric::Apparent,
                    bounds: metrics.bounds(100, 34),
                },
            )
            .unwrap();
        let terminal = crate::map::TerminalFrame::quantize(
            &layout,
            metrics,
            crate::map::TerminalViewport::new(clip),
        );
        let text = crate::map::TerminalText {
            glyphs: crate::map::Glyphs::Ascii,
        }
        .render(&provisional, &layout, &terminal, clip, ByteMetric::Apparent);
        assert!(
            text.contains("inside"),
            "snapshot preview should render its file: {text}"
        );
        let rows = crate::map::TerminalText {
            glyphs: crate::map::Glyphs::Ascii,
        }
        .render_map_rows_styled(
            &provisional,
            &layout,
            &terminal,
            clip,
            (|_| anstyle::Style::new(), |_| anstyle::Style::new()),
        );
        assert_eq!(rows.len(), 34);
        assert!(rows.iter().any(|row| row.contains("inside")));
        assert!(
            rows.iter()
                .all(|row| !row.contains("Root:") && !row.contains("Area:"))
        );
        assert!(fresh.totals.finish_batch(256).unwrap());
        let generation = fresh.totals.settled_generation().unwrap();
        let root = fresh
            .totals
            .project_settled_entry(&provisional_root(&handle), generation, &|| false)
            .unwrap();
        assert_eq!(root.entry.descendants.files, 1);
        assert_eq!(root.entry.subtree_bytes.apparent, Bytes::Partial(7));
        assert!(matches!(
            fresh
                .stage
                .lock()
                .unwrap()
                .verify_observed_indexed(&outside),
            Err(api::Error::DirectResnapshot)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fresh_direct_map_uses_stream_evidence_and_rejects_stale_pages() {
        use api::{
            direct_mft::{DirectQuery, DirectoryProgress, QueryPage},
            direct_supervisor::{DirectSupervisor, DirectSupervisorStatus},
        };
        use std::{ops::ControlFlow, sync::atomic::AtomicUsize};
        struct NoRefresh;
        impl api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                panic!("unexpected walk refresh")
            }
        }
        struct Query {
            root: PathBuf,
            generation: usize,
            sent: bool,
            stale_page: Arc<AtomicBool>,
            hold_scan: Arc<AtomicBool>,
        }
        impl Query {
            fn item(&self, name: &str) -> IndexedEntry {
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
                        observed_at: SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    },
                }
                .into_provisional_indexed()
            }
        }
        impl DirectQuery for Query {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                id: u64,
                cursor: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                assert_eq!(id, 1);
                assert!(cursor.is_none());
                let name = if self.generation == 0 || self.stale_page.load(Ordering::Acquire) {
                    "old"
                } else {
                    "fresh"
                };
                Ok(QueryPage {
                    entries: vec![self.item(name)],
                    next: None,
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                if self.sent {
                    if self.hold_scan.load(Ordering::Acquire) {
                        return Ok(Some(Vec::new()));
                    }
                    return Ok(None);
                }
                self.sent = true;
                Ok(Some(vec![self.item(if self.generation == 0 {
                    "old"
                } else {
                    "fresh"
                })]))
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::ErrorKind::NotFound.into())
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
        let api = api::Api::new(index.clone(), Arc::new(NoRefresh)).unwrap();
        let generation = Arc::new(AtomicUsize::new(0));
        let stale_page = Arc::new(AtomicBool::new(false));
        let hold_scan = Arc::new(AtomicBool::new(false));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let root = root.clone();
            let generation = generation.clone();
            let stale_page = stale_page.clone();
            let hold_scan = hold_scan.clone();
            move || {
                let generation = generation.fetch_add(1, Ordering::AcqRel);
                let root = root.clone();
                let stale_page = stale_page.clone();
                let hold_scan = hold_scan.clone();
                let (sender, worker) = api::direct_mft::spawn_direct_worker(4, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut Query {
                            root,
                            generation,
                            sent: false,
                            stale_page,
                            hold_scan,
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
        let paged_frames = Arc::new(AtomicUsize::new(0));
        let run = |api: api::Api, root: PathBuf| {
            let paged_frames = paged_frames.clone();
            let worker = std::thread::spawn(move || {
                let tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteMftRoot);
                let mut publish = |frame: Option<FreshPreviewFrame>| {
                    if let Some(FreshPreviewFrame::Paged(projection)) = frame {
                        assert!(
                            projection
                                .entries
                                .values()
                                .any(|entry| entry.entry.path.ends_with("fresh"))
                        );
                        assert!(
                            !projection
                                .entries
                                .values()
                                .any(|entry| entry.entry.path.ends_with("old"))
                        );
                        let metrics = crate::map::TerminalMetrics::default();
                        let clip = crate::map::CellRect {
                            left: 0,
                            top: 0,
                            right: 40,
                            bottom: 20,
                        };
                        let terminal = crate::map::TerminalFrame::quantize(
                            &projection.layout,
                            metrics,
                            crate::map::TerminalViewport::new(clip),
                        );
                        let text = crate::map::TerminalText {
                            glyphs: crate::map::Glyphs::Ascii,
                        }
                        .render(
                            &projection,
                            &projection.layout,
                            &terminal,
                            clip,
                            ByteMetric::Apparent,
                        );
                        assert!(
                            text.contains("fresh"),
                            "paged frame must show the newly scanned file: {text}"
                        );
                        assert!(!text.contains("old"));
                        paged_frames.fetch_add(1, Ordering::AcqRel);
                    }
                    ControlFlow::Continue(())
                };
                layout_direct_fresh_inner(
                    &api::Client::in_process(api),
                    &root,
                    &Treemap::with_minimum_footprint(1, 1),
                    DirectMapOptions {
                        metric: ByteMetric::Apparent,
                        bounds: LayoutRect {
                            left: 0.0,
                            top: 0.0,
                            right: 40.0,
                            bottom: 20.0,
                        },
                        limits: StagedTreeLimits {
                            max_children: 10,
                            max_retained: 10,
                        },
                    },
                    &tracker,
                    Some(&mut publish),
                    FreshPreviewBounds {
                        entries: 1,
                        path_bytes: usize::MAX,
                        layout: None,
                    },
                )
                .map_err(|error| error.to_string())
            });
            tokio::task::spawn_blocking(move || worker.join().expect("fresh map thread panicked"))
        };
        let fresh = tokio::time::timeout(Duration::from_secs(10), run(api.clone(), root.clone()))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(paged_frames.load(Ordering::Acquire), 1);
        assert_eq!(
            generation.load(Ordering::Acquire),
            2,
            "the handoff must not restart the scan"
        );
        assert!(
            fresh
                .entries
                .values()
                .any(|entry| entry.entry.path.ends_with("fresh"))
        );
        assert!(
            !fresh
                .entries
                .values()
                .any(|entry| entry.entry.path.ends_with("old"))
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        hold_scan.store(true, Ordering::Release);
        let saw_live_file = Arc::new(AtomicBool::new(false));
        let observed = saw_live_file.clone();
        let live_api = api.clone();
        let live_root = root.clone();
        let worker = std::thread::spawn(move || {
            let tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteMftRoot);
            let mut publish = |frame: Option<FreshPreviewFrame>| {
                if let Some(FreshPreviewFrame::Snapshot(snapshot)) = frame
                    && snapshot
                        .entries()
                        .any(|entry| entry.path.ends_with("fresh"))
                {
                    use crate::map::MapLayout;
                    let metrics = crate::map::TerminalMetrics::default();
                    let clip = crate::map::CellRect {
                        left: 0,
                        top: 0,
                        right: 100,
                        bottom: 34,
                    };
                    let layout = metrics
                        .treemap()
                        .layout(
                            &snapshot,
                            LayoutRequest {
                                root: snapshot.root().id,
                                metric: ByteMetric::Apparent,
                                bounds: metrics.bounds(100, 34),
                            },
                        )
                        .unwrap();
                    let terminal = crate::map::TerminalFrame::quantize(
                        &layout,
                        metrics,
                        crate::map::TerminalViewport::new(clip),
                    );
                    let text = crate::map::TerminalText {
                        glyphs: crate::map::Glyphs::Ascii,
                    }
                    .render(
                        &snapshot,
                        &layout,
                        &terminal,
                        clip,
                        ByteMetric::Apparent,
                    );
                    assert!(
                        text.contains("fresh"),
                        "fresh snapshot did not render the file: {text}"
                    );
                    observed.store(true, Ordering::Release);
                }
                ControlFlow::Continue(())
            };
            layout_direct_fresh_with_preview(
                &api::Client::in_process(live_api),
                &live_root,
                &Treemap::with_minimum_footprint(1, 1),
                DirectMapOptions {
                    metric: ByteMetric::Apparent,
                    bounds: LayoutRect {
                        left: 0.0,
                        top: 0.0,
                        right: 40.0,
                        bottom: 20.0,
                    },
                    limits: StagedTreeLimits {
                        max_children: 10,
                        max_retained: 10,
                    },
                },
                &tracker,
                LayoutRect {
                    left: 0.0,
                    top: 0.0,
                    right: 40.0,
                    bottom: 19.0,
                },
                &mut publish,
            )
            .map_err(|error| error.to_string())
        });
        let live_result = tokio::time::timeout(Duration::from_secs(8), async {
            while !saw_live_file.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        hold_scan.store(false, Ordering::Release);
        let completed = tokio::task::spawn_blocking(move || worker.join().unwrap())
            .await
            .unwrap();
        assert!(
            live_result.is_ok(),
            "fresh file did not appear before scan completion"
        );
        completed.unwrap();
        // Opt in after building the exact CLI under test. The default unit
        // test does not assume a binary exists or reuse a potentially stale one.
        if let Some(binary) = std::env::var_os("ZDIRSTAT_TEST_CLI_BIN") {
            let listener = api::ListenerConfig {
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
            let (stop, shutdown) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(listener.serve(async {
                let _ = shutdown.await;
            }));
            let previous = generation.load(Ordering::Acquire);
            let requested = root.clone();
            let output = tokio::time::timeout(
                Duration::from_secs(20),
                tokio::task::spawn_blocking(move || {
                    std::process::Command::new(binary)
                        .args([
                            "--server",
                            &format!("http://{address}"),
                            "--indexed",
                            "--refresh-index",
                            "--metric",
                            "apparent",
                            "--glyphs",
                            "ascii",
                        ])
                        .arg(requested)
                        .stdin(std::process::Stdio::null())
                        .output()
                        .unwrap()
                }),
            )
            .await
            .unwrap()
            .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "CLI failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                text.contains("fresh"),
                "CLI did not render fresh data: {text}"
            );
            assert!(
                !text.contains("old"),
                "CLI rendered old committed data: {text}"
            );
            assert_eq!(generation.load(Ordering::Acquire), previous + 1);
            if let Some(image) = std::env::var_os("ZDIRSTAT_TEST_CLI_SCREENSHOT") {
                hold_scan.store(true, Ordering::Release);
                let requested = root.clone();
                let screenshot_binary = std::env::var_os("ZDIRSTAT_TEST_CLI_BIN").unwrap();
                let screenshot = tokio::task::spawn_blocking(move || {
                    std::process::Command::new("uv")
                        .env("TERM", "xterm")
                        .args([
                            "run",
                            "scripts/conpty-screenshot.py",
                            "--settle",
                            "0.01",
                            "--timeout",
                            "15",
                            "--wait-for",
                            "fresh",
                            "--output",
                        ])
                        .arg(image)
                        .arg("--")
                        .arg(screenshot_binary)
                        .args([
                            "--server",
                            &format!("http://{address}"),
                            "--indexed",
                            "--refresh-index",
                            "--metric",
                            "apparent",
                            "--glyphs",
                            "ascii",
                        ])
                        .arg(requested)
                        .output()
                })
                .await
                .unwrap();
                hold_scan.store(false, Ordering::Release);
                let screenshot = screenshot.unwrap();
                assert!(
                    screenshot.status.success(),
                    "ConPTY screenshot failed: {}",
                    String::from_utf8_lossy(&screenshot.stderr)
                );
            }
            let _ = stop.send(());
            server.await.unwrap().unwrap();
        }
        stale_page.store(true, Ordering::Release);
        let stale = tokio::time::timeout(Duration::from_secs(10), run(api.clone(), root.clone()))
            .await
            .unwrap()
            .unwrap();
        assert!(
            stale.is_err(),
            "a page absent from the fresh stream must be rejected"
        );
        supervisor.shutdown().await;
    }

    #[test]
    fn map_replays_settled_entries_and_rejects_changed_passes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            id: EntryId(1),
            instance: "0123456789abcdef0123456789abcdef".into(),
            continuity: DirectContinuity::Observed,
        };
        let file = ObservedLink {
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
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(10),
                    allocated: Bytes::Known(10),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed();
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let mut stage = crate::api::direct_traversal_stage::DirectTraversalStage::new(
            handle.id,
            &root,
            protected.path(),
        )
        .unwrap();
        stage
            .append(handle.id, std::slice::from_ref(&file), 0)
            .unwrap();
        totals.attach_stage(Arc::new(Mutex::new(stage))).unwrap();
        totals.page(std::slice::from_ref(&file)).unwrap();
        assert!(totals.finish_batch(256).unwrap());
        let generation = totals.settled_generation().unwrap();
        let unknown = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        let raw_root = IndexedEntry {
            entry: Entry {
                id: handle.id,
                parent: None,
                path: root,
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
            },
            links: None,
            direct_coverage: Coverage::Partial,
            newest_file_mtime: None,
            earliest_file_birth: None,
        };
        let root = totals
            .project_settled_entry(&raw_root, generation, &|| false)
            .unwrap();
        let source = DirectMapSource {
            totals: &totals,
            handle: handle.clone(),
            generation,
            replay: FakeReplay {
                items: vec![file.clone()],
                calls: Cell::new(0),
                omit_second: false,
            },
        };
        let request = LayoutRequest {
            root: handle.id,
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 40.0,
                bottom: 20.0,
            },
        };
        let layout = Treemap::with_minimum_footprint(1, 1)
            .one_level()
            .layout_source_directory(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: 10,
                },
                request,
                10,
                &|| false,
            )
            .unwrap();
        assert!(!layout.layout.tiles.is_empty());
        assert_eq!(source.replay.calls.get(), 2);
        let tree = Treemap::with_minimum_footprint(1, 1)
            .layout_source_tree(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: 10,
                },
                request,
                10,
                &|| false,
            )
            .unwrap();
        assert!(tree.entries.contains_key(&EntryId(2)));
        assert_eq!(tree.unknown_count, None);
        let changed = DirectMapSource {
            totals: &totals,
            handle,
            generation,
            replay: FakeReplay {
                items: vec![file],
                calls: Cell::new(0),
                omit_second: true,
            },
        };
        assert!(
            Treemap::with_minimum_footprint(1, 1)
                .one_level()
                .layout_source_directory(
                    SourceDirectory {
                        directory: root.clone(),
                        reference_at: SystemTime::now(),
                        source: &changed,
                        max_children: 10
                    },
                    request,
                    10,
                    &|| false
                )
                .is_err()
        );
        totals.invalidate();
        assert!(
            source
                .visit_children(&root, &|| false, &mut |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn local_direct_map_reads_pages_without_requesting_a_refresh() {
        use crate::api::direct_mft::{DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct NoRefresh;
        impl api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                panic!("unexpected refresh")
            }
        }
        struct Query {
            item: IndexedEntry,
            valid: Arc<AtomicBool>,
            pages: Arc<AtomicUsize>,
        }
        impl DirectQuery for Query {
            fn verify(&self) -> io::Result<()> {
                if self.valid.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(io::Error::other("generation invalidated"))
                }
            }
            fn page(
                &mut self,
                id: u64,
                cursor: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                assert_eq!(id, 1);
                assert!(cursor.is_none());
                self.pages.fetch_add(1, Ordering::AcqRel);
                Ok(QueryPage {
                    entries: vec![self.item.clone()],
                    next: None,
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                panic!("unexpected scan")
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::ErrorKind::NotFound.into())
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let item = ObservedLink {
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
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(10),
                    allocated: Bytes::Known(10),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed();
        let valid = Arc::new(AtomicBool::new(true));
        let pages = Arc::new(AtomicUsize::new(0));
        let (sender, worker) = api::direct_mft::spawn_direct_worker(4, {
            let valid = valid.clone();
            let pages = pages.clone();
            move |requests| {
                api::direct_mft::serve_direct_requests(&mut Query { item, valid, pages }, requests);
                Ok(())
            }
        })
        .unwrap();
        sender.mark_test_observed();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());
        let tracker = crate::loading::LoadingTracker::new(LoadingKind::LocalMftRoot);
        let make_options = || DirectMapOptions {
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 40.0,
                bottom: 20.0,
            },
            limits: StagedTreeLimits {
                max_children: 10,
                max_retained: 10,
            },
        };
        let layout = layout_direct_existing(
            &client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            make_options(),
            &tracker,
        )
        .unwrap();
        assert_eq!(
            layout.entries[&EntryId(2)].entry.subtree_bytes.apparent,
            Bytes::Partial(10)
        );
        assert_eq!(
            layout.entries[&EntryId(1)].entry.coverage,
            Coverage::Partial
        );
        assert_eq!(layout.unknown_count, None);
        assert!(pages.load(Ordering::Acquire) >= 3);
        let remote_client = api::Client::in_process(api.clone());
        let remote_tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteMftRoot);
        let remote = layout_direct_existing(
            &remote_client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            make_options(),
            &remote_tracker,
        )
        .unwrap();
        assert_eq!(
            remote.entries[&EntryId(2)].entry.subtree_bytes.apparent,
            Bytes::Partial(10)
        );
        let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let server_api = api.clone();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let listener = api::ListenerConfig {
                    port: 0,
                    ..Default::default()
                }
                .bind(server_api)
                .await
                .unwrap();
                let address = *listener
                    .addresses()
                    .iter()
                    .find(|address| address.is_ipv4())
                    .unwrap();
                address_tx.send(address).unwrap();
                listener
                    .serve(async {
                        let _ = shutdown.await;
                    })
                    .await
                    .unwrap();
            });
        });
        let address = address_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let network_client = api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let network_tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteMftRoot);
        let network = layout_direct_existing(
            &network_client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            make_options(),
            &network_tracker,
        )
        .unwrap();
        assert_eq!(
            network.entries[&EntryId(2)].entry.subtree_bytes.apparent,
            Bytes::Partial(10)
        );
        valid.store(false, Ordering::Release);
        assert!(
            layout_direct_existing(
                &client,
                &root,
                &Treemap::with_minimum_footprint(1, 1),
                make_options(),
                &tracker
            )
            .is_err()
        );
        api.detach_direct(&root).unwrap();
        let _ = stop.send(());
        server.join().unwrap();
        worker.join().unwrap().unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a read-only NTFS image with sample/hello.txt and sample/sub/hardlink.txt"]
    fn local_direct_map_reads_real_ntfs_image_without_a_snapshot() {
        use crate::api::direct_mft::{
            self, Checkpoint, DirectoryNode, Guarded, MemoryFrontier, QuerySession, Raw,
            VerifiedObservation, WithMetadata,
        };
        use crate::scan::ntfs_index::DirectoryIndex;
        use std::{num::NonZeroUsize, ops::ControlFlow};
        struct NoRefresh;
        impl api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                panic!("unexpected refresh")
            }
        }
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let worker_root = root.clone();
        let (sender, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            let volume = ntfs_mft::Volume::from_fixture_image(&image).map_err(io::Error::other)?;
            let mft = volume.raw_mft().map_err(io::Error::other)?;
            let mut index = DirectoryIndex::new(
                mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?,
            )?;
            let volume_root = index.root_reference()?;
            let mut sample = None;
            index.visit_children(
                volume_root,
                || false,
                |child| {
                    if child.directory
                        && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                    {
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )?;
            let reference = sample.ok_or_else(|| io::Error::other("sample directory missing"))?;
            let metadata = VerifiedObservation::new(&mft, index, mft.volume_serial(), || Ok(()))?;
            let checkpoint = Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 1,
                generation: 1,
                continuity: DirectContinuity::Observed,
            };
            let guarded = Guarded::new(
                Raw(&mft),
                || Ok(checkpoint.clone()),
                |_, path: &Path| {
                    if path.starts_with(&worker_root) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                },
            );
            let source = WithMetadata::new(
                guarded,
                |parent: &Path, link: &direct_mft::LinkIdentity| metadata.read(parent, link),
                |_, path: &Path| {
                    if path.starts_with(&worker_root) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                },
            );
            let mut query = QuerySession::new(
                source,
                DirectoryNode {
                    reference,
                    id: 1,
                    path: worker_root.clone(),
                },
                MemoryFrontier::new(128)?,
                128,
            )?;
            direct_mft::serve_direct_requests(&mut query, requests);
            Ok(())
        })
        .unwrap();
        sender.mark_test_observed();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());
        let tracker = crate::loading::LoadingTracker::new(LoadingKind::LocalMftRoot);
        let layout = layout_direct_existing(
            &client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            DirectMapOptions {
                metric: ByteMetric::Apparent,
                bounds: LayoutRect {
                    left: 0.0,
                    top: 0.0,
                    right: 80.0,
                    bottom: 40.0,
                },
                limits: StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
            },
            &tracker,
        )
        .unwrap();
        let root_entry = &layout.entries[&EntryId(1)].entry;
        assert_eq!(root_entry.descendants.files, 2);
        assert_eq!(root_entry.subtree_bytes.apparent, Bytes::Partial(5));
        assert_eq!(root_entry.coverage, Coverage::Partial);
        assert!(
            layout
                .entries
                .values()
                .any(|entry| entry.entry.path.ends_with("hello.txt"))
        );
        let metrics = crate::map::TerminalMetrics::default();
        let clip = crate::map::CellRect {
            left: 0,
            top: 0,
            right: 80,
            bottom: 20,
        };
        let frame = crate::map::TerminalFrame::quantize(
            &layout.layout,
            metrics,
            crate::map::TerminalViewport::new(clip),
        );
        let text = crate::map::TerminalText {
            glyphs: crate::map::Glyphs::Ascii,
        }
        .render(&layout, &layout.layout, &frame, clip, ByteMetric::Apparent);
        assert!(text.contains("hello.txt"), "{text}");
        assert!(text.contains("Coverage: partial"), "{text}");
        assert!(
            text.contains("Unknown apparent bytes: count unavailable"),
            "{text}"
        );
        api.detach_direct(&root).unwrap();
        worker.join().unwrap().unwrap();
    }
}
