use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use opentelemetry::trace::FutureExt;
use tokio::{runtime::Builder, sync::watch, time};

use crate::{
    api::{Client, Error, Progress, RefreshPhase, RefreshReply, SnapshotResponse, StreamEvent},
    index::{
        Commit, CompletedScan, CompletedSubtreeScan, EntryDelta, MAX_SNAPSHOT_ENTRIES, Revision,
        RootDelta,
    },
    snapshot::{ByteAttribution, Coverage, Entry, EntryId, EntryKind, Snapshot, SnapshotTimes},
    telemetry::{self, Context, Outcome},
};

use self::metrics::Recovery;
use super::FrameError;

mod metrics;

const RETRY: Duration = Duration::from_millis(500);

pub(super) fn retry_preview_page(error: &Error) -> bool {
    matches!(
        error,
        Error::Transport(_) | Error::Timeout | Error::Disconnected
    ) || matches!(error, Error::Response { status, .. } if *status == 429 || *status >= 500)
}

struct PendingPreview {
    generation: u64,
    base: Revision,
    data: crate::api::SnapshotData,
}

/// One bounded latest-value slot. Clears discard buffered data immediately;
/// a later snapshot in the same generation is allowed after scan fallback.
struct PreviewBatch {
    latest: Option<u64>,
    closed: Option<u64>,
    pending: Option<PendingPreview>,
    next: time::Instant,
}

impl PreviewBatch {
    fn new(now: time::Instant) -> Self {
        Self {
            latest: None,
            closed: None,
            pending: None,
            next: now,
        }
    }

    fn accepts(&self, generation: u64) -> bool {
        self.latest.is_none_or(|latest| generation >= latest)
            && self.closed.is_none_or(|closed| generation > closed)
    }

    fn push(&mut self, generation: u64, base: Revision, data: crate::api::SnapshotData) -> bool {
        if !self.accepts(generation) {
            return false;
        }
        self.latest = Some(generation);
        self.pending = Some(PendingPreview {
            generation,
            base,
            data,
        });
        true
    }

    fn clear(&mut self, generation: u64, terminal: bool) -> bool {
        if !self.accepts(generation) {
            return false;
        }
        self.latest = Some(generation);
        self.pending = None;
        if terminal {
            self.closed = Some(generation);
        }
        true
    }

    fn close_current(&mut self) {
        self.pending = None;
        if let Some(generation) = self.latest {
            self.closed = Some(generation);
        }
    }

    fn take_ready(&mut self, now: time::Instant, interval: Duration) -> Option<PendingPreview> {
        if now < self.next {
            return None;
        }
        let pending = self.pending.take()?;
        self.next = now + interval;
        Some(pending)
    }
}

#[derive(Clone, Default)]
pub(super) struct LiveView {
    pub snapshot: Option<Arc<Snapshot>>,
    pub(super) preview: Option<(u64, Arc<Snapshot>)>,
    pub snapshot_limit: bool,
    pub revision: Option<Revision>,
    pub progress: Option<Progress>,
    pub loading: Option<crate::loading::LoadingProgress>,
    pub connected: bool,
    pub catching_up: bool,
    pub problem: Option<String>,
    pub refresh_problem: Option<String>,
}

pub(super) struct LiveFeed {
    pub view: watch::Receiver<LiveView>,
    pub endpoint: String,
    stop: Option<watch::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl LiveFeed {
    pub fn start(
        client: Client,
        root: PathBuf,
        canonical: PathBuf,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_mode(client, root, canonical, interval, false, false)
    }

    /// Show only first-scan previews until the paged committed view is ready.
    pub fn start_initial(
        client: Client,
        root: PathBuf,
        canonical: PathBuf,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_mode(client, root, canonical, interval, true, false)
    }

    fn start_mode(
        client: Client,
        root: PathBuf,
        canonical: PathBuf,
        interval: Duration,
        initial_only: bool,
        request_refresh: bool,
    ) -> io::Result<Self> {
        let endpoint = client.endpoint();
        let (updates, view) = watch::channel(LiveView::default());
        let (stop, mut stopped) = watch::channel(());
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let parent = Context::current();
        let worker = thread::Builder::new()
            .name("zdirstat-live".into())
            .spawn(move || {
                let operation = telemetry::operation_with_parent("tui.live.follow", &parent);
                runtime.block_on(async {
                    tokio::select! {
                        _ = stopped.changed() => {}
                        _ = follow(client, root, canonical, crate::flow::presentation_batch_interval(interval), updates, initial_only, request_refresh) => {}
                    }
                }.with_context(operation.context().clone()));
                metrics::connected(false);
                operation.finish(Outcome::Success);
            })?;
        Ok(Self {
            view,
            endpoint,
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}

impl Drop for LiveFeed {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn follow(
    client: Client,
    mut root: PathBuf,
    canonical: PathBuf,
    interval: Duration,
    updates: watch::Sender<LiveView>,
    initial_only: bool,
    request_refresh: bool,
) {
    let mut state = LiveView::default();
    let mut replica = Replica::default();
    let mut needs_snapshot = true;
    let mut next_materialize = time::Instant::now();
    let mut first_snapshot = Some(time::Instant::now());
    let mut disconnected_at = None;
    metrics::connected(false);
    'connect: loop {
        if needs_snapshot {
            let operation = telemetry::operation("tui.live.snapshot");
            let prior = state.clone();
            let report = |completed, total| {
                let mut loading = prior.clone();
                loading.problem = None;
                loading.loading = Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::RemoteIndexBytes,
                    completed,
                    total,
                });
                updates.send_replace(loading);
            };
            report(0, None);
            let mut response = fetch_snapshot(&client, &mut root, &canonical, &report)
                .with_context(operation.context().clone())
                .await;
            if matches!(&response, Err(Error::Response { code, .. }) if code == "index_limit") {
                if initial_only {
                    // The paged view can handle a root too large for a full
                    // snapshot. Subscribe from the current watermark while it
                    // loads so an active scan can still show its preview.
                    response = client.status().await.map(|status| SnapshotResponse {
                        watermark: status.watermark,
                        snapshot: None,
                    });
                } else {
                    operation.finish_result(&response);
                    state.snapshot_limit = true;
                    updates.send_replace(state);
                    return std::future::pending().await;
                }
            }
            // A committed snapshot can coexist with an active initial scan.
            // Keep the preview subscription alive until the paged view has
            // actually taken over, without retaining a second full snapshot.
            let response = response.map(|mut response| {
                if initial_only {
                    response.snapshot = None;
                }
                response
            });
            let result = response
                .map_err(FrameError::from)
                .and_then(|response| replica.reset(&root, response));
            operation.finish_result(&result);
            match result {
                Ok(()) => {
                    needs_snapshot = false;
                    state = LiveView {
                        connected: true,
                        catching_up: true,
                        ..LiveView::default()
                    };
                    if replica.snapshot.is_some() {
                        metrics::snapshot(replica.entries.len(), "http");
                    }
                    replica.publish(&mut state, &updates);
                    observe_view(&state, &replica, &mut first_snapshot);
                }
                Err(error) => {
                    disconnected(
                        &mut state,
                        &updates,
                        &mut disconnected_at,
                        Recovery::SnapshotFailure,
                        error.to_string(),
                    );
                    time::sleep(RETRY).await;
                    continue;
                }
            }
        }

        let operation = telemetry::operation("tui.live.subscribe");
        let subscribed = async {
            if initial_only {
                client.subscribe_preview_semantic(replica.revision).await
            } else {
                client.subscribe_preview(replica.revision).await
            }
        }
        .with_context(operation.context().clone())
        .await;
        operation.finish_result(&subscribed);
        let mut stream = match subscribed {
            Ok(stream) => stream,
            Err(error) => {
                disconnected(
                    &mut state,
                    &updates,
                    &mut disconnected_at,
                    Recovery::SubscribeFailure,
                    error.to_string(),
                );
                time::sleep(RETRY).await;
                continue;
            }
        };
        let mut replay_to = replica.revision;
        let mut preview_batch = PreviewBatch::new(time::Instant::now());
        let mut paged_tasks = tokio::task::JoinSet::new();
        let mut pending_page: Option<(crate::api::PreviewDirectoryRequest, Revision)> = None;
        let mut latest_page: Option<(u64, Revision, u64, Revision)> = None;
        let mut next_page = time::Instant::now();
        state.refresh_problem = None;
        let refresh = async {
            loop {
                let reply = client.refresh(&root).await?;
                if reply != RefreshReply::Busy {
                    return Ok::<(), Error>(());
                }
                time::sleep(RETRY).await;
            }
        };
        tokio::pin!(refresh);
        let mut admitted = initial_only || !request_refresh;
        loop {
            let event = {
                let event = stream.recv();
                tokio::pin!(event);
                loop {
                    tokio::select! {
                        _ = time::sleep_until(next_page), if pending_page.is_some() && paged_tasks.is_empty() => {
                            let (request, base) = pending_page.take().expect("pending page");
                            let client = client.clone();
                            paged_tasks.spawn(async move {
                                let (_, result) = crate::api::bounded_preview_page(&client, request.clone(), None).await;
                                let result = result.and_then(|page| page.ok_or_else(|| Error::Protocol("preview root is unavailable".into())));
                                (request, base, result)
                            });
                            next_page = time::Instant::now() + interval;
                        }
                        result = paged_tasks.join_next(), if !paged_tasks.is_empty() => {
                            if let Some(Ok((request, base, result))) = result
                                && latest_page.is_some_and(|(generation, latest_base, epoch, revision)| {
                                    (generation, latest_base, epoch) == (request.generation, base, request.epoch)
                                        && request.revision <= revision
                                })
                                && replica.revision == base && !replica.dirty
                                && preview_batch.accepts(request.generation)
                            {
                                match result {
                                    Ok(page) if crate::api::valid_preview_batch(&request, &page) => {
                                        match super::local_scan::provisional_page_snapshot(page) {
                                            Ok(snapshot) if dunce::simplified(&snapshot.root().path) == dunce::simplified(&root) => {
                                                state.preview = Some((request.generation, Arc::new(snapshot)));
                                                state.refresh_problem = None;
                                                replica.publish(&mut state, &updates);
                                                observe_view(&state, &replica, &mut first_snapshot);
                                            }
                                            _ => {
                                                state.refresh_problem = Some("Invalid scan preview page".into());
                                                replica.publish(&mut state, &updates);
                                            }
                                        }
                                    }
                                    Ok(_) => {
                                        state.refresh_problem = Some("Invalid scan preview page".into());
                                        replica.publish(&mut state, &updates);
                                    }
                                    Err(error) if latest_page != Some((request.generation, base, request.epoch, request.revision)) => {
                                        // A newer descriptor is already queued; an
                                        // expired older page is not a current error.
                                        let _ = error;
                                    }
                                    Err(error) => {
                                        if retry_preview_page(&error) && pending_page.is_none() {
                                            pending_page = Some((request, base));
                                            next_page = next_page.max(time::Instant::now() + RETRY);
                                        }
                                        state.refresh_problem = Some(format!("Scan preview unavailable: {error}"));
                                        replica.publish(&mut state, &updates);
                                    }
                                }
                            }
                        }
                        reply = &mut refresh, if !admitted => {
                            admitted = true;
                            match reply {
                                Ok(()) => {}
                                Err(Error::Response { message, .. }) => state.refresh_problem = Some(message),
                                Err(error) => {
                                    disconnected(&mut state, &updates, &mut disconnected_at, Recovery::RefreshFailure, error.to_string());
                                    needs_snapshot = false;
                                    time::sleep(RETRY).await;
                                    continue 'connect;
                                }
                            }
                            state.catching_up = replica.dirty || replica.revision.0 < replay_to.0;
                            replica.publish(&mut state, &updates);
                        }
                        _ = time::sleep_until(next_materialize), if replica.dirty => {
                            let started = time::Instant::now();
                            let result = replica.materialize();
                            metrics::materialized(started.elapsed(), result.is_ok());
                            if let Err(error) = result {
                                disconnected(&mut state, &updates, &mut disconnected_at, Recovery::MaterializeFailure, error.to_string());
                                needs_snapshot = true;
                                continue 'connect;
                            }
                            if replica.snapshot.is_some() {
                                metrics::snapshot(replica.entries.len(), "stream");
                            }
                            next_materialize = time::Instant::now() + interval;
                            state.catching_up = !admitted || replica.revision.0 < replay_to.0;
                            replica.publish(&mut state, &updates);
                            observe_view(&state, &replica, &mut first_snapshot);
                        }
                        _ = time::sleep_until(preview_batch.next), if preview_batch.pending.is_some() => {
                            let pending = preview_batch.take_ready(time::Instant::now(), interval).expect("ready preview");
                            replica.preview(&mut state, &root, &root, pending.generation, pending.base, Some(pending.data));
                            replica.publish(&mut state, &updates);
                            observe_view(&state, &replica, &mut first_snapshot);
                        }
                        result = &mut event => break result,
                    }
                }
            };
            match event {
                Ok(StreamEvent::Ready { watermark }) => {
                    replay_to = watermark;
                    state.connected = true;
                    state.problem = None;
                    metrics::connected(true);
                    if let Some(started) = disconnected_at.take() {
                        metrics::reconnected(started.elapsed());
                    }
                }
                Ok(StreamEvent::Progress { roots }) => {
                    state.progress = roots.into_iter().find(|progress| {
                        dunce::simplified(&progress.root) == dunce::simplified(&root)
                    });
                    if state
                        .progress
                        .as_ref()
                        .is_some_and(|progress| progress.phase == RefreshPhase::Complete)
                    {
                        state.refresh_problem = None;
                        state.preview = None;
                        preview_batch.close_current();
                        pending_page = None;
                        latest_page = None;
                        paged_tasks.abort_all();
                    }
                }
                Ok(StreamEvent::Preview {
                    generation,
                    instance,
                    base,
                    root: preview_root,
                    snapshot,
                    problem,
                    paged,
                }) => {
                    if dunce::simplified(&preview_root) == dunce::simplified(&root)
                        && replica.revision == base
                        && !replica.dirty
                    {
                        if !preview_batch.accepts(generation) {
                            continue;
                        }
                        if let Some(descriptor) = paged {
                            if latest_page.is_some_and(
                                |(old_generation, old_base, old_epoch, old_revision)| {
                                    old_generation == generation
                                        && old_base == base
                                        && (descriptor.epoch, descriptor.revision)
                                            < (old_epoch, old_revision)
                                },
                            ) {
                                continue;
                            }
                            if preview_batch.clear(generation, false) {
                                let next =
                                    (generation, base, descriptor.epoch, descriptor.revision);
                                let changed_attempt = latest_page.is_none_or(
                                    |(old_generation, old_base, old_epoch, _)| {
                                        (old_generation, old_base, old_epoch)
                                            != (generation, base, descriptor.epoch)
                                    },
                                );
                                if changed_attempt {
                                    paged_tasks.abort_all();
                                }
                                latest_page = Some(next);
                                pending_page = Some((
                                    crate::api::PreviewDirectoryRequest {
                                        instance,
                                        root: preview_root.clone(),
                                        generation,
                                        epoch: descriptor.epoch,
                                        revision: descriptor.revision,
                                        directory: None,
                                        after: None,
                                        before: None,
                                        limit: crate::api::MAX_QUERY_PAGE,
                                    },
                                    base,
                                ));
                                if state.preview.as_ref().is_some_and(|(old, _)| {
                                    *old < generation || (*old == generation && changed_attempt)
                                }) {
                                    state.preview = None;
                                    replica.publish(&mut state, &updates);
                                }
                            }
                            continue;
                        }
                        pending_page = None;
                        latest_page = None;
                        paged_tasks.abort_all();
                        let mut clear_visible = snapshot.is_none() || problem.is_some();
                        let accepted = if let Some(problem) = problem {
                            if preview_batch.clear(generation, true) {
                                state.refresh_problem = Some(problem);
                                true
                            } else {
                                false
                            }
                        } else if let Some(data) = snapshot {
                            if data.entries.len() > MAX_SNAPSHOT_ENTRIES as usize {
                                clear_visible = true;
                                if preview_batch.clear(generation, true) {
                                    state.refresh_problem =
                                        Some("Live scan preview exceeds its entry limit".into());
                                    true
                                } else {
                                    false
                                }
                            } else {
                                preview_batch.push(generation, base, *data)
                            }
                        } else {
                            preview_batch.clear(generation, false)
                        };
                        if accepted
                            && state.preview.as_ref().is_some_and(|(current, _)| {
                                *current < generation || (clear_visible && *current == generation)
                            })
                        {
                            state.preview = None;
                        }
                    }
                }
                Ok(StreamEvent::Commit { commit }) => {
                    pending_page = None;
                    latest_page = None;
                    paged_tasks.abort_all();
                    if initial_only {
                        if replica.revision.0.checked_add(1) != Some(commit.revision.0) {
                            disconnected(
                                &mut state,
                                &updates,
                                &mut disconnected_at,
                                Recovery::StreamGap,
                                "Stream gap. Reloading the indexed snapshot…".into(),
                            );
                            needs_snapshot = true;
                            break;
                        }
                        // The paged committed view takes over independently.
                        // Until then, keep accepting provisional frames based
                        // on each newly committed watermark without retaining
                        // an ever-growing in-memory replica.
                        replica.revision = commit.revision;
                        preview_batch = PreviewBatch::new(time::Instant::now());
                        state.snapshot = None;
                        state.preview = None;
                        state.revision = None;
                        state.catching_up = replica.revision.0 < replay_to.0;
                        updates.send_replace(state.clone());
                        continue;
                    }
                    preview_batch.close_current();
                    // A preview is based on the global watermark, so any commit
                    // invalidates it, including one for another configured root.
                    if state.preview.take().is_some() {
                        state.snapshot = None;
                        state.revision = None;
                    }
                    state.refresh_problem = None;
                    let measurement = telemetry::enabled().then(|| {
                        let entries = commit
                            .roots
                            .iter()
                            .find(|delta| {
                                dunce::simplified(&delta.root) == dunce::simplified(&root)
                            })
                            .map(|delta| delta.entries.len());
                        (time::Instant::now(), entries)
                    });
                    let result = replica.apply(&root, commit);
                    if replica.entries.len() > MAX_SNAPSHOT_ENTRIES as usize {
                        state.snapshot_limit = true;
                        updates.send_replace(state);
                        return std::future::pending().await;
                    }
                    if let Some((started, entries)) = measurement {
                        metrics::applied(entries, started.elapsed(), result.is_ok());
                    }
                    if let Err(error) = result {
                        disconnected(
                            &mut state,
                            &updates,
                            &mut disconnected_at,
                            Recovery::InvalidCommit,
                            error.to_string(),
                        );
                        needs_snapshot = true;
                        break;
                    }
                }
                Ok(StreamEvent::CommitPaged { revision }) if initial_only => {
                    if stream.acknowledge(revision).await.is_err() {
                        disconnected(
                            &mut state,
                            &updates,
                            &mut disconnected_at,
                            Recovery::StreamClosed,
                            "Could not acknowledge scan progress".into(),
                        );
                        needs_snapshot = true;
                        break;
                    }
                    pending_page = None;
                    latest_page = None;
                    paged_tasks.abort_all();
                    replica.revision = revision;
                    preview_batch = PreviewBatch::new(time::Instant::now());
                    state.snapshot = None;
                    state.preview = None;
                    state.revision = None;
                    state.catching_up = replica.revision.0 < replay_to.0;
                    updates.send_replace(state.clone());
                    continue;
                }
                Ok(StreamEvent::Resnapshot { watermark, .. }) if initial_only => {
                    // This feed owns no committed replica. It can safely
                    // resume at the server's new watermark and wait for a
                    // fresh provisional frame while the paged view loads.
                    replica.revision = watermark;
                    state.snapshot = None;
                    state.preview = None;
                    state.revision = None;
                    disconnected(
                        &mut state,
                        &updates,
                        &mut disconnected_at,
                        Recovery::StreamGap,
                        "Scan preview reconnecting…".into(),
                    );
                    needs_snapshot = false;
                    break;
                }
                Err(Error::UnexpectedRevision { .. }) if initial_only => {
                    // If status is temporarily unavailable, reconnect from
                    // the last accepted watermark and let the server issue a
                    // resnapshot if replay is no longer possible.
                    if let Ok(status) = client.status().await {
                        replica.revision = status.watermark;
                    }
                    state.snapshot = None;
                    state.preview = None;
                    state.revision = None;
                    disconnected(
                        &mut state,
                        &updates,
                        &mut disconnected_at,
                        Recovery::StreamGap,
                        "Scan preview reconnecting…".into(),
                    );
                    needs_snapshot = false;
                    break;
                }
                Ok(StreamEvent::CommitPaged { .. } | StreamEvent::Resnapshot { .. })
                | Err(Error::UnexpectedRevision { .. }) => {
                    if initial_only {
                        state.snapshot = None;
                        state.preview = None;
                        state.revision = None;
                        updates.send_replace(state);
                        return std::future::pending().await;
                    }
                    disconnected(
                        &mut state,
                        &updates,
                        &mut disconnected_at,
                        Recovery::StreamGap,
                        "Stream gap. Reloading the indexed snapshot…".into(),
                    );
                    needs_snapshot = true;
                    break;
                }
                Err(error) => {
                    disconnected(
                        &mut state,
                        &updates,
                        &mut disconnected_at,
                        Recovery::StreamClosed,
                        error.to_string(),
                    );
                    needs_snapshot = false;
                    break;
                }
            }
            state.catching_up = !admitted || replica.dirty || replica.revision.0 < replay_to.0;
            replica.publish(&mut state, &updates);
            metrics::watermarks(replica.revision, state.revision);
        }
        time::sleep(RETRY).await;
    }
}

async fn fetch_snapshot(
    client: &Client,
    root: &mut PathBuf,
    canonical: &Path,
    progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
) -> Result<SnapshotResponse, Error> {
    match client.snapshot_with_progress(root, progress).await {
        Err(Error::Response { status, code, .. })
            if canonical != root.as_path() && (status == 404 || code == "invalid_request") =>
        {
            let response = client.snapshot_with_progress(canonical, progress).await?;
            canonical.clone_into(root);
            Ok(response)
        }
        response => response,
    }
}

fn observe_view(state: &LiveView, replica: &Replica, first: &mut Option<time::Instant>) {
    metrics::watermarks(replica.revision, state.revision);
    if state.snapshot.is_some()
        && let Some(started) = first.take()
    {
        metrics::first_snapshot(started.elapsed());
    }
}

fn disconnected(
    state: &mut LiveView,
    updates: &watch::Sender<LiveView>,
    disconnected_at: &mut Option<time::Instant>,
    reason: Recovery,
    problem: String,
) {
    let transition = disconnected_at.is_none();
    disconnected_at.get_or_insert_with(time::Instant::now);
    metrics::recovery(reason, transition);
    state.connected = false;
    if state.preview.take().is_some() {
        state.snapshot = None;
        state.revision = None;
    }
    state.progress = None;
    state.loading = None;
    state.refresh_problem = None;
    state.problem = Some(problem);
    updates.send_replace(state.clone());
}

impl LiveView {
    #[cfg(test)]
    pub fn status(&self, displayed: Option<Revision>) -> String {
        self.status_with_loading(displayed, 0, true)
    }

    pub(super) fn status_with_loading(
        &self,
        displayed: Option<Revision>,
        frame: usize,
        unicode: bool,
    ) -> String {
        let separator = if unicode { " · " } else { " - " };
        let caption = |status: &str| {
            displayed.map_or_else(
                || status.into(),
                |revision| format!("{status}{separator}revision {}", revision.0),
            )
        };
        if let Some(problem) = &self.problem {
            let status = if displayed.is_some() {
                if unicode {
                    "Disconnected · stale"
                } else {
                    "Disconnected - stale"
                }
            } else {
                "Disconnected"
            };
            return format!("{} | {problem}", caption(status));
        }
        if let Some(problem) = &self.refresh_problem {
            return format!("{} | {problem}", caption("Refresh unavailable"));
        }
        if let Some(loading) = self.loading {
            return crate::loading::progress_line(loading, frame, unicode);
        }
        let preview_page_limited = self.preview.as_ref().is_some_and(|(_, snapshot)| {
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == super::local_scan::PREVIEW_PAGE_LIMIT_MESSAGE)
        });
        if let Some(progress) = &self.progress {
            match progress.phase {
                RefreshPhase::Failed => {
                    let detail = progress.message.as_deref().unwrap_or("See daemon logs");
                    return format!("{} | {detail}", caption("Refresh failed"));
                }
                RefreshPhase::Queued | RefreshPhase::Scanning | RefreshPhase::Committing => {
                    if progress.phase == RefreshPhase::Committing {
                        return format!(
                            "{} | {} observed | {} issues  {}",
                            caption("Saving index"),
                            progress.observed,
                            progress.issues,
                            crate::loading::animation_icon(frame, unicode)
                        );
                    }
                    let catch_up = progress
                        .message
                        .as_deref()
                        .is_some_and(|message| message.starts_with(crate::api::CATCH_UP_MESSAGE));
                    let stage = if catch_up && self.preview.is_some() {
                        if unicode {
                            "Rechecking · provisional"
                        } else {
                            "Rechecking - provisional"
                        }
                    } else if catch_up {
                        "Rechecking"
                    } else if self.preview.is_some() {
                        if unicode {
                            "Scanning · provisional"
                        } else {
                            "Scanning - provisional"
                        }
                    } else if self.snapshot.is_some() {
                        "Refreshing"
                    } else {
                        "First scan"
                    };
                    let stage = if preview_page_limited {
                        format!("{stage} | partial directory")
                    } else {
                        stage.to_owned()
                    };
                    let detail = progress
                        .message
                        .as_deref()
                        .map(|message| {
                            if catch_up {
                                message
                                    .strip_prefix(crate::api::CATCH_UP_MESSAGE)
                                    .unwrap_or(message)
                                    .trim_start_matches(". ")
                            } else {
                                message
                            }
                        })
                        .filter(|message| progress.issues > 0 && !message.is_empty())
                        .map(|message| {
                            let mut chars = message.chars();
                            let bounded: String = chars.by_ref().take(512).collect();
                            let truncated = chars.next().is_some();
                            let glyphs = if unicode {
                                crate::map::Glyphs::Utf8
                            } else {
                                crate::map::Glyphs::Ascii
                            };
                            let escaped = crate::map::escape_label(bounded.as_ref(), glyphs);
                            format!(" | {escaped}{}", if truncated { "..." } else { "" })
                        })
                        .unwrap_or_default();
                    if let Some(loading) = progress.display_loading() {
                        return format!(
                            "{} | {} | {} issues{}",
                            caption(&stage),
                            crate::loading::progress_line(loading, frame, unicode),
                            progress.issues,
                            detail
                        );
                    }
                    return format!(
                        "{} | {} observed | {} issues{}",
                        caption(&stage),
                        progress.observed,
                        progress.issues,
                        detail
                    );
                }
                RefreshPhase::Complete => {}
            }
        }
        if self.preview.is_some() {
            let status = if unicode {
                "Scanning · provisional"
            } else {
                "Scanning - provisional"
            };
            return if preview_page_limited {
                format!("{} | partial directory", caption(status))
            } else {
                caption(status)
            };
        }
        if let Some(snapshot) = &self.snapshot {
            if self.catching_up {
                return caption("Refreshing");
            }
            let coverage = match snapshot.root().coverage {
                _ if snapshot.root().stale => "Stale",
                Coverage::Complete => "Live",
                _ if unicode => "Live · partial scan",
                _ => "Live - partial scan",
            };
            caption(coverage)
        } else {
            caption(if self.connected {
                "First scan"
            } else {
                "Connecting"
            })
        }
    }
}

impl crate::loading::LoadingSource for LiveView {
    fn progress(&self) -> crate::loading::LoadingProgress {
        if let Some(loading) = self.loading {
            return loading;
        }
        if let Some(progress) = self.progress.as_ref().and_then(Progress::display_loading) {
            return progress;
        }
        crate::loading::LoadingProgress {
            kind: crate::loading::LoadingKind::RemoteIndex,
            completed: self
                .progress
                .as_ref()
                .map_or(0, |progress| progress.observed),
            total: None,
        }
    }
}

#[cfg(test)]
mod tests;

#[derive(Default)]
struct Replica {
    revision: Revision,
    snapshot: Option<Arc<Snapshot>>,
    entries: BTreeMap<EntryId, Entry>,
    paths: BTreeMap<PathBuf, EntryId>,
    children: BTreeMap<EntryId, BTreeSet<EntryId>>,
    root: Option<EntryId>,
    times: Option<SnapshotTimes>,
    dirty: bool,
    scan: Option<CompletedScan>,
    branches: BTreeMap<EntryId, CompletedSubtreeScan>,
}

impl Replica {
    fn preview(
        &self,
        state: &mut LiveView,
        root: &Path,
        preview_root: &Path,
        generation: u64,
        base: Revision,
        data: Option<crate::api::SnapshotData>,
    ) {
        if dunce::simplified(preview_root) != dunce::simplified(root)
            || self.revision != base
            || self.dirty
        {
            return;
        }
        match data {
            Some(data) => match data.into_snapshot() {
                Ok(snapshot)
                    if dunce::simplified(&snapshot.root().path) == dunce::simplified(root) =>
                {
                    state.preview = Some((generation, Arc::new(snapshot)));
                }
                _ => {
                    state.preview = None;
                    state.problem = Some("Invalid provisional scan data".into());
                }
            },
            None if state
                .preview
                .as_ref()
                .is_some_and(|(current, _)| *current == generation) =>
            {
                state.preview = None;
            }
            None => {}
        }
    }
    fn reset(&mut self, root: &Path, response: SnapshotResponse) -> Result<(), FrameError> {
        let mut initialized = Self {
            revision: response.watermark,
            ..Self::default()
        };
        if let Some(mut data) = response.snapshot {
            initialized.scan = data.completed_scan.take();
            initialized.branches = data
                .subtree_scans
                .drain(..)
                .map(|scan| (scan.entry, scan))
                .collect();
            let snapshot = data.into_snapshot()?;
            if dunce::simplified(&snapshot.root().path) != dunce::simplified(root)
                || snapshot.root().kind != EntryKind::Directory
            {
                return Err("Snapshot does not match the requested index root".into());
            }
            initialized.root = Some(snapshot.root().id);
            initialized.times = Some(snapshot.times());
            for entry in snapshot.entries().cloned() {
                initialized.insert(entry);
            }
            initialized.snapshot = Some(Arc::new(snapshot));
        }
        *self = initialized;
        Ok(())
    }

    fn apply(&mut self, root: &Path, commit: Commit) -> Result<(), FrameError> {
        if self.revision.0.checked_add(1) != Some(commit.revision.0) {
            return Err("Nonconsecutive index revision".into());
        }
        let mut deltas = commit
            .roots
            .into_iter()
            .filter(|delta| dunce::simplified(&delta.root) == dunce::simplified(root));
        if let Some(delta) = deltas.next() {
            if deltas.next().is_some() {
                return Err("Duplicate root delta in index revision".into());
            }
            self.apply_root(delta)?;
        }
        self.revision = commit.revision;
        Ok(())
    }

    fn apply_root(&mut self, delta: RootDelta) -> Result<(), FrameError> {
        let mut edits = BTreeMap::new();
        for change in delta.entries {
            let (id, entry) = match change {
                EntryDelta::Remove(id) => (id, None),
                EntryDelta::Upsert(indexed) => (indexed.entry.id, Some(indexed.entry)),
            };
            if edits.insert(id, entry).is_some() {
                return Err("Duplicate entry delta in index revision".into());
            }
        }
        let root = self.validate(&delta.root, &edits)?;
        for (&id, entry) in &edits {
            if let Some(old) = self.entries.remove(&id) {
                self.paths.remove(&old.path);
                if let Some(parent) = old.parent
                    && let Some(children) = self.children.get_mut(&parent)
                {
                    children.remove(&id);
                    if children.is_empty() {
                        self.children.remove(&parent);
                    }
                }
                if entry.as_ref().is_none_or(|new| {
                    old.path != new.path || old.object != new.object || old.kind != new.kind
                }) {
                    self.branches.remove(&id);
                }
            }
        }
        for entry in edits.into_values().flatten() {
            self.insert(entry);
        }
        if let Some(scan) = delta.completed_scan {
            self.branches.clear();
            self.scan = Some(scan);
        }
        for branch in delta.subtree_scans {
            if self
                .entries
                .get(&branch.entry)
                .is_some_and(|entry| entry.path == branch.path)
            {
                self.branches.insert(branch.entry, branch);
            }
        }
        let reference_at = delta.reference_at;
        self.times = Some(self.scan.as_ref().map_or(
            SnapshotTimes {
                started_at: reference_at,
                finished_at: reference_at,
                reference_at,
            },
            |scan| SnapshotTimes {
                reference_at,
                ..scan.times
            },
        ));
        self.root = root;
        self.dirty = true;
        Ok(())
    }

    // Validate the staged post-images before advancing the applied watermark.
    // Unedited children only need checking when their parent's path or kind changes.
    fn validate(
        &self,
        root: &Path,
        edits: &BTreeMap<EntryId, Option<Entry>>,
    ) -> Result<Option<EntryId>, FrameError> {
        let entry_after = |id| {
            edits
                .get(&id)
                .map_or_else(|| self.entries.get(&id), Option::as_ref)
        };
        let check_parent = |entry: &Entry| {
            entry.parent.map_or_else(
                || entry.kind == EntryKind::Directory && entry.path == root,
                |parent| {
                    entry_after(parent).is_some_and(|parent| {
                        parent.kind == EntryKind::Directory
                            && entry.path.parent() == Some(parent.path.as_path())
                    })
                },
            )
        };
        let mut paths = BTreeSet::new();
        for (&id, entry) in edits {
            if let Some(entry) = entry
                && (!check_parent(entry)
                    || !paths.insert(&entry.path)
                    || self.paths.get(&entry.path).is_some_and(|other| {
                        *other != id
                            && entry_after(*other).is_some_and(|other| other.path == entry.path)
                    }))
            {
                return Err("Invalid entry in index delta".into());
            }
            let changes_parent = self.entries.get(&id).is_some_and(|old| {
                entry
                    .as_ref()
                    .is_none_or(|new| old.path != new.path || old.kind != new.kind)
            });
            if changes_parent
                && self
                    .children
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter_map(|child| entry_after(*child))
                    .any(|child| !check_parent(child))
            {
                return Err("Index delta leaves an invalid parent".into());
            }
        }
        let next_root = edits
            .values()
            .flatten()
            .find(|entry| entry.parent.is_none())
            .map(|entry| entry.id)
            .or_else(|| {
                self.root
                    .filter(|id| entry_after(*id).is_some_and(|entry| entry.parent.is_none()))
            });
        let remaining = self.entries.len()
            - edits
                .keys()
                .filter(|id| self.entries.contains_key(id))
                .count()
            + edits.values().flatten().count();
        if next_root.is_none() && remaining != 0 {
            return Err("Index delta has entries but no root".into());
        }
        Ok(next_root)
    }

    fn insert(&mut self, entry: Entry) {
        if let Some(parent) = entry.parent {
            self.children.entry(parent).or_default().insert(entry.id);
        }
        self.paths.insert(entry.path.clone(), entry.id);
        self.entries.insert(entry.id, entry);
    }

    fn materialize(&mut self) -> Result<(), FrameError> {
        if !self.dirty {
            return Ok(());
        }
        let mut issues = self
            .scan
            .as_ref()
            .map_or_else(Vec::new, |scan| scan.issues.clone());
        let mut ordered: Vec<_> = self.branches.values().collect();
        ordered.sort_by_key(|branch| branch.scan.times.finished_at);
        for branch in ordered {
            issues.retain(|issue| !issue.path.starts_with(&branch.path));
            issues.extend(branch.scan.issues.iter().cloned());
        }
        if self.scan.is_none() {
            crate::index::describe_unreported_gaps(self.entries.values(), &mut issues);
        }
        self.snapshot = self
            .root
            .zip(self.times)
            .map(|(root, times)| {
                Snapshot::new(
                    root,
                    self.entries.values().cloned(),
                    times,
                    ByteAttribution::OncePerObject,
                    issues,
                )
                .map(Arc::new)
            })
            .transpose()?;
        self.dirty = false;
        Ok(())
    }

    fn publish(&self, state: &mut LiveView, updates: &watch::Sender<LiveView>) {
        if !self.dirty {
            if let Some((_, snapshot)) = &state.preview {
                state.snapshot = Some(Arc::clone(snapshot));
                state.revision = None;
            } else if let Some(snapshot) = &self.snapshot {
                state.snapshot = Some(Arc::clone(snapshot));
                state.revision = Some(self.revision);
            } else {
                state.snapshot = None;
                state.revision = Some(self.revision);
            }
        }
        updates.send_if_modified(|view| {
            let same_snapshot = match (&view.snapshot, &state.snapshot) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            };
            if same_snapshot
                && view.revision == state.revision
                && view.connected == state.connected
                && view.catching_up == state.catching_up
                && view.progress == state.progress
                && view.problem == state.problem
                && view.refresh_problem == state.refresh_problem
            {
                return false;
            }
            *view = state.clone();
            true
        });
    }
}
