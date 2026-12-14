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
const MIN_MATERIALIZE_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Clone, Default)]
pub(super) struct LiveView {
    pub snapshot: Option<Arc<Snapshot>>,
    pub(super) preview: Option<(u64, Arc<Snapshot>)>,
    pub(super) paged_preview: Option<crate::api::ScanPreviewDescriptor>,
    pub snapshot_limit: bool,
    pub revision: Option<Revision>,
    pub progress: Option<Progress>,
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
                        _ = follow(client, root, canonical, interval.max(MIN_MATERIALIZE_INTERVAL), updates, initial_only, request_refresh) => {}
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
            let response = if initial_only {
                match initial_snapshot_response(&client, &mut root, &canonical)
                    .with_context(operation.context().clone())
                    .await
                {
                    Ok(None) => {
                        operation.finish(Outcome::Success);
                        // The paged feed owns an already committed root.
                        return std::future::pending().await;
                    }
                    Ok(Some(response)) => Ok(response),
                    Err(error) => Err(error),
                }
            } else {
                fetch_snapshot(&client, &mut root, &canonical)
                    .with_context(operation.context().clone())
                    .await
            };
            if matches!(&response, Err(Error::Response { code, .. }) if code == "index_limit") {
                operation.finish_result(&response);
                if initial_only {
                    return std::future::pending().await;
                }
                state.snapshot_limit = true;
                updates.send_replace(state);
                return std::future::pending().await;
            }
            if initial_only && matches!(&response, Ok(response) if response.snapshot.is_some()) {
                operation.finish_result(&response);
                return std::future::pending().await;
            }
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
        let subscribed = client
            .subscribe_preview(replica.revision)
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
                    state.progress = roots.into_iter().find(|progress| progress.root == root);
                    if state
                        .progress
                        .as_ref()
                        .is_some_and(|progress| progress.phase == RefreshPhase::Complete)
                    {
                        state.refresh_problem = None;
                        state.preview = None;
                        state.paged_preview = None;
                    }
                }
                Ok(StreamEvent::Preview {
                    generation,
                    instance,
                    base,
                    root: preview_root,
                    snapshot,
                    paged,
                    problem,
                }) => {
                    if let Some(descriptor) = paged {
                        if initial_only
                            && preview_root == root
                            && base <= replica.revision
                            && !replica.dirty
                            && descriptor.instance == instance
                            && descriptor.root == root
                            && descriptor.base == base
                            && descriptor.generation == generation
                            && snapshot.is_none()
                            && problem.is_none()
                            && state.paged_preview.as_ref().is_none_or(|current| {
                                current.instance != descriptor.instance
                                    || (current.generation, current.epoch, current.revision)
                                        <= (
                                            descriptor.generation,
                                            descriptor.epoch,
                                            descriptor.revision,
                                        )
                            })
                        {
                            state.preview = None;
                            state.paged_preview = Some(descriptor);
                            state.refresh_problem = None;
                        }
                    } else {
                        if state.paged_preview.as_ref().is_some_and(|current| {
                            current.instance == instance
                                && current.root == preview_root
                                && (current.generation == generation
                                    || (snapshot.is_some() && current.generation < generation))
                        }) {
                            state.paged_preview = None;
                        }
                        replica.preview(
                            &mut state,
                            &root,
                            &preview_root,
                            generation,
                            base,
                            snapshot.map(|data| *data),
                        );
                    }
                    if preview_root == root
                        && (replica.revision == base || (initial_only && base <= replica.revision))
                        && !replica.dirty
                        && let Some(problem) = problem
                    {
                        if state
                            .preview
                            .as_ref()
                            .is_some_and(|(current, _)| *current <= generation)
                        {
                            state.preview = None;
                        }
                        state.refresh_problem = Some(problem);
                    }
                }
                Ok(StreamEvent::Commit { commit }) => {
                    let affected = commit.roots.iter().any(|delta| {
                        crate::query::scope_in_root(&delta.root, &root).is_some()
                            || crate::query::scope_in_root(&root, &delta.root).is_some()
                    });
                    if initial_only && affected {
                        state.snapshot = None;
                        state.preview = None;
                        state.paged_preview = None;
                        state.revision = None;
                        updates.send_replace(state);
                        return std::future::pending().await;
                    }
                    // Paged preview requests are fenced against changes to this
                    // root and overlapping roots. An unrelated commit need not
                    // erase an initial scan that is still in progress.
                    let had_preview = if initial_only && !affected {
                        false
                    } else {
                        state.preview.take().is_some() | state.paged_preview.take().is_some()
                    };
                    if had_preview {
                        state.snapshot = None;
                        state.revision = None;
                    }
                    state.refresh_problem = None;
                    let measurement = telemetry::enabled().then(|| {
                        let entries = commit
                            .roots
                            .iter()
                            .find(|delta| delta.root == root)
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
                    // A large commit has no root list in the stream event. Ask
                    // the pinned status for overlapping root revisions before
                    // acknowledging it without materializing its contents.
                    let safe = if revision.0 == replica.revision.0.saturating_add(1) {
                        if let Some(preview) = &state.paged_preview {
                            client.status().await.is_ok_and(|status| {
                                crate::api::preview_scope_current(
                                    &status,
                                    &root,
                                    preview.base,
                                    revision,
                                )
                            })
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if safe && stream.acknowledge(revision).await.is_ok() {
                        replica.revision = revision;
                    } else {
                        state.snapshot = None;
                        state.preview = None;
                        state.paged_preview = None;
                        state.revision = None;
                        updates.send_replace(state);
                        return std::future::pending().await;
                    }
                }
                Ok(StreamEvent::CommitPaged { .. } | StreamEvent::Resnapshot { .. })
                | Err(Error::UnexpectedRevision { .. }) => {
                    if initial_only {
                        state.snapshot = None;
                        state.preview = None;
                        state.paged_preview = None;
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

// An initial preview only needs the committed watermark, not the committed
// tree. In particular, avoid materializing a large already-indexed root merely
// to discover that the independent paged feed can display it.
async fn initial_snapshot_response(
    client: &Client,
    root: &mut PathBuf,
    canonical: &Path,
) -> Result<Option<SnapshotResponse>, Error> {
    if let Ok(status) = client.status().await {
        let exact = status
            .roots
            .iter()
            .find(|entry| entry.root == *root)
            .or_else(|| status.roots.iter().find(|entry| entry.root == canonical))
            .or_else(|| {
                status.roots.iter().find(|entry| {
                    dunce::simplified(&entry.root) == dunce::simplified(root)
                        || dunce::simplified(&entry.root) == dunce::simplified(canonical)
                })
            });
        if let Some(entry) = exact {
            root.clone_from(&entry.root);
            if entry.revision != Revision(0) {
                return Ok(None);
            }
            return Ok(Some(SnapshotResponse {
                watermark: status.watermark,
                snapshot: None,
            }));
        }
    }
    fetch_snapshot(client, root, canonical).await.map(Some)
}

async fn fetch_snapshot(
    client: &Client,
    root: &mut PathBuf,
    canonical: &Path,
) -> Result<SnapshotResponse, Error> {
    match client.snapshot(root).await {
        Err(Error::Response { status, code, .. })
            if canonical != root.as_path() && (status == 404 || code == "invalid_request") =>
        {
            let response = client.snapshot(canonical).await?;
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
    let had_preview = state.preview.take().is_some() | state.paged_preview.take().is_some();
    if had_preview {
        state.snapshot = None;
        state.revision = None;
    }
    state.progress = None;
    state.refresh_problem = None;
    state.problem = Some(problem);
    updates.send_replace(state.clone());
}

impl LiveView {
    pub fn status(&self, displayed: Option<Revision>) -> String {
        let caption = |status: &str| {
            displayed.map_or_else(
                || status.into(),
                |revision| format!("{status} · revision {}", revision.0),
            )
        };
        if let Some(problem) = &self.problem {
            let status = if displayed.is_some() {
                "Disconnected · stale"
            } else {
                "Disconnected"
            };
            return format!("{} | {problem}", caption(status));
        }
        if let Some(problem) = &self.refresh_problem {
            return format!("{} | {problem}", caption("Refresh unavailable"));
        }
        if let Some(progress) = &self.progress {
            match progress.phase {
                RefreshPhase::Failed => {
                    let detail = progress.message.as_deref().unwrap_or("See daemon logs");
                    return format!("{} | {detail}", caption("Refresh failed"));
                }
                RefreshPhase::Queued | RefreshPhase::Scanning | RefreshPhase::Committing => {
                    let stage = if self.preview.is_some() || self.paged_preview.is_some() {
                        "Scanning · provisional"
                    } else if self.snapshot.is_some() {
                        "Refreshing"
                    } else {
                        "First scan"
                    };
                    return format!(
                        "{} | {} observed | {} issues",
                        caption(stage),
                        progress.observed,
                        progress.issues
                    );
                }
                RefreshPhase::Complete => {}
            }
        }
        if self.preview.is_some() || self.paged_preview.is_some() {
            return caption("Scanning · provisional");
        }
        if let Some(snapshot) = &self.snapshot {
            if self.catching_up {
                return caption("Refreshing");
            }
            let coverage = match snapshot.root().coverage {
                _ if snapshot.root().stale => "Stale",
                Coverage::Complete => "Live",
                _ => "Live · partial scan",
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
        if preview_root != root || self.revision != base || self.dirty {
            return;
        }
        match data {
            Some(data) => match data.into_snapshot() {
                Ok(snapshot) if snapshot.root().path == root => {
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
            if snapshot.root().path != root || snapshot.root().kind != EntryKind::Directory {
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
        let mut deltas = commit.roots.into_iter().filter(|delta| delta.root == root);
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
            match change {
                EntryDelta::Remove(id) => {
                    edits.insert(id, None);
                }
                EntryDelta::Upsert(indexed) => {
                    edits.insert(indexed.entry.id, Some(indexed.entry));
                }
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
            if state.paged_preview.is_some() {
                state.snapshot = None;
                state.revision = None;
            } else if let Some((_, snapshot)) = &state.preview {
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
                && view.paged_preview == state.paged_preview
            {
                return false;
            }
            *view = state.clone();
            true
        });
    }
}
