//! Generation-fenced provisional results for a requested full refresh.
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::{Client, ForceRefreshState, StreamEvent};
use crate::{index::Revision, snapshot::Snapshot};

const PREVIEW_PAGE_INTERVAL: Duration = Duration::from_millis(500);
type PreviewPageTask = (
    super::PreviewDirectoryRequest,
    PreviewBrowse,
    Revision,
    Result<Option<super::PreviewDirectoryPage>, super::Error>,
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewBrowse {
    pub directory: Option<crate::snapshot::EntryId>,
    pub after: Option<crate::snapshot::EntryId>,
    pub before: Option<crate::snapshot::EntryId>,
}

fn matches_browse_request(
    selected: Option<&Mutex<PreviewBrowse>>,
    requested: PreviewBrowse,
) -> bool {
    selected.is_none_or(|selected| selected.lock().is_ok_and(|selected| *selected == requested))
}

fn reset_browse(selected: Option<&Mutex<PreviewBrowse>>, requested: &mut Option<PreviewBrowse>) {
    *requested = None;
    if let Some(selected) = selected
        && let Ok(mut selected) = selected.lock()
    {
        *selected = PreviewBrowse::default();
    }
}

fn admit_preview_page(last: &mut Option<(u64, Instant)>, epoch: u64, now: Instant) -> bool {
    if last.is_some_and(|(previous_epoch, previous)| {
        previous_epoch == epoch && now.saturating_duration_since(previous) < PREVIEW_PAGE_INTERVAL
    }) {
        return false;
    }
    *last = Some((epoch, now));
    true
}

fn navigation_due(
    selected: PreviewBrowse,
    requested: Option<PreviewBrowse>,
    last: &mut Option<(u64, Instant)>,
    epoch: u64,
    now: Instant,
) -> bool {
    Some(selected) != requested && admit_preview_page(last, epoch, now)
}

fn preview_base_visible(base: Revision, committed: Revision) -> bool {
    base <= committed
}

fn deferred_preview_ready(event: &StreamEvent, committed: Revision) -> bool {
    matches!(event, StreamEvent::Preview { base, .. } if preview_base_visible(*base, committed))
}

fn preview_page_current(
    page_base: Revision,
    page_epoch: u64,
    latest_base: Option<Revision>,
    latest: Option<&super::PreviewDescriptor>,
) -> bool {
    latest_base == Some(page_base) && latest.is_some_and(|view| view.epoch == page_epoch)
}

fn ensure_fresh_scope(snapshot: &Snapshot, scope: Option<&Path>) -> Result<(), String> {
    let root = &snapshot.root().path;
    let visible = match scope {
        Some(scope) => crate::query::scope_in_root(scope, root)
            .ok_or("requested scope is outside the refreshed root")?,
        None => root.clone(),
    };
    if snapshot.entries().any(|entry| {
        entry.stale && (entry.path.starts_with(&visible) || visible.starts_with(&entry.path))
    }) {
        return Err("refresh retained stale entries; a refreshed-only view is unavailable".into());
    }
    Ok(())
}

fn freshness_scope_ack(
    root: &Path,
    requested: Option<&Path>,
    reported: Option<&Path>,
) -> Result<bool, String> {
    match requested {
        None if reported.is_none() => Ok(true),
        None => Err("server verified a different freshness scope".into()),
        Some(scope) => {
            let expected = crate::query::scope_in_root(scope, root)
                .ok_or("requested scope is outside the refreshed root")?;
            match reported {
                None => Ok(false),
                Some(actual) if actual == expected => Ok(true),
                Some(_) => Err("server verified a different freshness scope".into()),
            }
        }
    }
}

#[cfg(test)]
mod preview_throttle_tests {
    use super::*;

    #[test]
    fn freshness_scope_requires_matching_server_acknowledgement() {
        let root = if cfg!(windows) {
            Path::new(r"C:\fixture")
        } else {
            Path::new("/fixture")
        };
        let selected = root.join("selected");
        assert!(freshness_scope_ack(root, None, None).unwrap());
        assert!(freshness_scope_ack(root, Some(&selected), Some(&selected)).unwrap());
        assert!(!freshness_scope_ack(root, Some(&selected), None).unwrap());
        assert!(freshness_scope_ack(root, None, Some(&selected)).is_err());
        assert!(freshness_scope_ack(root, Some(&selected), Some(root)).is_err());
        assert!(freshness_scope_ack(root, Some(root.parent().unwrap()), None).is_err());
    }

    #[test]
    fn page_reads_are_throttled_but_new_attempts_start_immediately() {
        let start = Instant::now();
        let mut last = None;
        assert!(admit_preview_page(&mut last, 1, start));
        assert!(!admit_preview_page(
            &mut last,
            1,
            start + Duration::from_millis(499)
        ));
        assert!(admit_preview_page(
            &mut last,
            1,
            start + Duration::from_millis(500)
        ));
        assert!(admit_preview_page(
            &mut last,
            2,
            start + Duration::from_millis(501)
        ));
        assert!(!admit_preview_page(
            &mut last,
            2,
            start + Duration::from_millis(502)
        ));
    }

    #[test]
    fn navigation_and_failed_requests_resume_without_new_scan_events() {
        let start = Instant::now();
        let root = PreviewBrowse::default();
        let child = PreviewBrowse {
            directory: Some(crate::snapshot::EntryId(7)),
            ..root
        };
        let mut last = None;
        assert!(navigation_due(root, None, &mut last, 1, start));
        assert!(!navigation_due(
            child,
            Some(root),
            &mut last,
            1,
            start + Duration::from_millis(250)
        ));
        assert!(navigation_due(
            child,
            Some(root),
            &mut last,
            1,
            start + Duration::from_millis(500)
        ));
        assert!(!navigation_due(
            child,
            Some(child),
            &mut last,
            1,
            start + Duration::from_secs(1)
        ));
        // Clearing the last successful request after a failure permits a
        // bounded retry even if no new scan event arrives.
        assert!(navigation_due(
            root,
            None,
            &mut last,
            1,
            start + Duration::from_secs(1)
        ));
    }

    #[test]
    fn old_directory_response_is_not_selected_after_navigation() {
        let selected = Mutex::new(PreviewBrowse::default());
        let root = PreviewBrowse::default();
        assert!(matches_browse_request(Some(&selected), root));
        let child = PreviewBrowse {
            directory: Some(crate::snapshot::EntryId(42)),
            ..root
        };
        *selected.lock().unwrap() = child;
        assert!(!matches_browse_request(Some(&selected), root));
        assert!(matches_browse_request(Some(&selected), child));
        selected.lock().unwrap().after = Some(crate::snapshot::EntryId(100));
        assert!(!matches_browse_request(Some(&selected), child));
    }

    #[test]
    fn new_preview_attempt_discards_previous_directory_and_cursor() {
        let child = PreviewBrowse {
            directory: Some(crate::snapshot::EntryId(42)),
            after: Some(crate::snapshot::EntryId(100)),
            before: None,
        };
        let selected = Mutex::new(child);
        let mut requested = Some(child);
        reset_browse(Some(&selected), &mut requested);
        assert_eq!(*selected.lock().unwrap(), PreviewBrowse::default());
        assert_eq!(requested, None);
        assert!(!matches_browse_request(Some(&selected), child));
    }

    #[test]
    fn committed_revisions_do_not_invalidate_an_independent_preview_attempt() {
        let descriptor = super::super::PreviewDescriptor {
            epoch: 7,
            revision: Revision(3),
            files_sized: 1,
            files_found: 2,
            discovery_complete: false,
        };
        assert!(preview_base_visible(Revision(10), Revision(10)));
        assert!(preview_base_visible(Revision(10), Revision(11)));
        assert!(!preview_base_visible(Revision(12), Revision(11)));
        assert!(preview_page_current(
            Revision(10),
            7,
            Some(Revision(10)),
            Some(&descriptor)
        ));
        assert!(!preview_page_current(
            Revision(11),
            7,
            Some(Revision(10)),
            Some(&descriptor)
        ));
        assert!(!preview_page_current(
            Revision(10),
            8,
            Some(Revision(10)),
            Some(&descriptor)
        ));
    }

    #[test]
    fn future_preview_waits_for_its_base_revision() {
        let event = StreamEvent::Preview {
            generation: 1,
            instance: "instance".into(),
            base: Revision(11),
            root: std::env::temp_dir(),
            snapshot: None,
            paged: None,
            problem: None,
        };
        assert!(!deferred_preview_ready(&event, Revision(10)));
        assert!(deferred_preview_ready(&event, Revision(11)));
        assert!(deferred_preview_ready(&event, Revision(12)));
    }
}

/// A completed refresh can be too large to materialize as one snapshot.
pub enum ForcedRefreshResult {
    Snapshot {
        snapshot: Snapshot,
        watermark: Revision,
    },
    Paged {
        root: std::path::PathBuf,
        watermark: Revision,
    },
}

/// Provisional frames are never committed evidence or cleanup authority.
#[expect(
    clippy::large_enum_variant,
    reason = "bounded preview updates are transferred as a single value"
)]
pub enum ForcedRefreshUpdate {
    /// A committed stream revision was acknowledged; previews remain provisional.
    Committed {
        watermark: Revision,
    },
    /// Scan progress adapted for a local loading display.
    Progress(crate::loading::LoadingProgress),
    Preview(Snapshot),
    /// A bounded paged preview and its scan-local progress.
    Paged {
        instance: String,
        root: std::path::PathBuf,
        generation: u64,
        descriptor: super::PreviewDescriptor,
        /// The first bounded root page, if it was still available when read.
        page: Option<super::PreviewDirectoryPage>,
        /// The directory and cursor used to obtain the page.
        page_request: Option<PreviewBrowse>,
    },
    /// Entries checked for retained stale data after a large refresh.
    Verifying {
        checked: u64,
    },
    Clear,
    Problem(String),
}

/// Subscribe before admission, accept only the admitted generation, and return
/// the committed snapshot only after its ticket reports completion.
pub async fn stream_forced_refresh(
    client: &Client,
    requested: &Path,
    publish: impl FnMut(ForcedRefreshUpdate),
) -> Result<Snapshot, String> {
    match stream_forced_refresh_inner(client, requested, publish, false, None, None).await? {
        ForcedRefreshResult::Snapshot { snapshot, .. } => Ok(snapshot),
        ForcedRefreshResult::Paged { .. } => Err("refreshed index requires a paged view".into()),
    }
}

/// Refresh and permit a bounded paged result after checking that no entries
/// retained from an earlier scan are being presented as fresh.
pub async fn stream_forced_refresh_paged(
    client: &Client,
    requested: &Path,
    publish: impl FnMut(ForcedRefreshUpdate),
) -> Result<ForcedRefreshResult, String> {
    stream_forced_refresh_inner(client, requested, publish, true, None, None).await
}

pub(crate) async fn stream_forced_refresh_browsing(
    client: &Client,
    requested: &Path,
    directory: Arc<Mutex<PreviewBrowse>>,
    scope: &Path,
    publish: impl FnMut(ForcedRefreshUpdate),
) -> Result<ForcedRefreshResult, String> {
    stream_forced_refresh_inner(
        client,
        requested,
        publish,
        true,
        Some(directory),
        Some(scope),
    )
    .await
}

/// Follow the already-running first scan without scheduling a second full scan.
/// All preview pages remain fenced by the active instance, generation, base
/// revision and preview epoch. A committed root replaces the preview.
pub(crate) async fn stream_initial_scan_browsing(
    client: &Client,
    root: &Path,
    scope: &Path,
    directory: Arc<Mutex<PreviewBrowse>>,
    mut publish: impl FnMut(ForcedRefreshUpdate),
) -> Result<ForcedRefreshResult, String> {
    loop {
        match initial_scan_attempt(client, root, scope, &directory, &mut publish).await {
            Ok(result) => return Ok(result),
            Err(InitialScanError::Fatal(error)) => {
                publish(ForcedRefreshUpdate::Clear);
                return Err(error);
            }
            Err(InitialScanError::Retry(error)) => {
                publish(ForcedRefreshUpdate::Clear);
                publish(ForcedRefreshUpdate::Problem(format!(
                    "Initial scan reconnecting: {error}"
                )));
                if let Ok(mut selected) = directory.lock() {
                    *selected = PreviewBrowse::default();
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

enum InitialScanError {
    Retry(String),
    Fatal(String),
}

impl InitialScanError {
    fn api(error: super::Error) -> Self {
        let retry = matches!(
            &error,
            super::Error::Transport(_)
                | super::Error::Timeout
                | super::Error::Disconnected
                | super::Error::UnexpectedRevision { .. }
        ) || matches!(&error, super::Error::Response { status, .. } if *status == 429 || *status >= 500);
        if retry {
            Self::Retry(error.to_string())
        } else {
            Self::Fatal(error.to_string())
        }
    }
}

async fn initial_scan_attempt(
    client: &Client,
    root: &Path,
    scope: &Path,
    directory: &Arc<Mutex<PreviewBrowse>>,
    publish: &mut impl FnMut(ForcedRefreshUpdate),
) -> Result<ForcedRefreshResult, InitialScanError> {
    let initial = client.status().await.map_err(InitialScanError::api)?;
    let mut cursor = initial.watermark;
    let mut stream = client
        .subscribe_preview(cursor)
        .await
        .map_err(InitialScanError::api)?;
    let active = initial.progress.iter().any(|progress| {
        dunce::simplified(&progress.root) == dunce::simplified(root)
            && matches!(
                progress.phase,
                super::RefreshPhase::Queued
                    | super::RefreshPhase::Scanning
                    | super::RefreshPhase::Committing
            )
    });
    if !active
        && initial.roots.iter().any(|item| {
            dunce::simplified(&item.root) == dunce::simplified(root) && item.revision == Revision(0)
        })
    {
        let reply = client.refresh(root).await.map_err(InitialScanError::api)?;
        if reply == super::RefreshReply::Busy {
            return Err(InitialScanError::Retry("refresh queue is full".into()));
        }
    }
    let mut current: Option<(String, u64, Revision, super::PreviewDescriptor)> = None;
    let mut task = tokio::task::JoinSet::<(
        super::PreviewDirectoryRequest,
        PreviewBrowse,
        Result<Option<super::PreviewDirectoryPage>, super::Error>,
    )>::new();
    let mut last = None;
    let mut last_loading: Option<(crate::loading::LoadingProgress, Instant)> = None;
    let mut requested = None;
    let mut poll = tokio::time::interval(Duration::from_millis(250));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = task.join_next(), if !task.is_empty() => {
                if let Some(Ok((request, browse, page))) = result
                    && let Some((instance, generation, base, descriptor)) = &current
                    && request.instance == *instance && request.generation == *generation
                    && request.epoch == descriptor.epoch && *base == cursor
                    && matches_browse_request(Some(directory), browse)
                {
                    match page {
                        Ok(Some(page)) if super::bridge::proxy::valid_preview_page(&request, &page) => {
                            let mut descriptor = descriptor.clone();
                            descriptor.revision = request.revision;
                            publish(ForcedRefreshUpdate::Paged { instance: instance.clone(), root: root.to_path_buf(), generation: *generation, descriptor, page: Some(page), page_request: Some(browse) });
                        }
                        Ok(None) => { requested = None; }
                        Err(super::Error::Protocol(error)) => return Err(InitialScanError::Fatal(error)),
                        _ => { requested = None; }
                    }
                }
            }
            _ = poll.tick() => {
                let status = client.status().await.map_err(InitialScanError::api)?;
                if let Some(progress) = status.progress.iter().find(|progress| dunce::simplified(&progress.root) == dunce::simplified(root))
                    && let Some(loading) = progress.display_loading()
                    && last_loading.is_none_or(|(previous, at)| previous.kind != loading.kind || (previous != loading && at.elapsed() >= PREVIEW_PAGE_INTERVAL))
                {
                    publish(ForcedRefreshUpdate::Progress(loading));
                    last_loading = Some((loading, Instant::now()));
                }
                let selected = status.roots.iter().find(|item| dunce::simplified(&item.root) == dunce::simplified(root)).ok_or_else(|| InitialScanError::Retry("configured root is temporarily unavailable".into()))?;
                if selected.revision != Revision(0) {
                    match client.resolve_directory_scope(root, scope, status.watermark, 4096).await {
                        Ok(Some(_)) => return Ok(ForcedRefreshResult::Paged { root: root.to_path_buf(), watermark: status.watermark }),
                        Ok(None) => {},
                        Err(error) if error.watermark_changed() => continue,
                        Err(error) => return Err(InitialScanError::api(error)),
                    }
                    if status.progress.iter().any(|progress| dunce::simplified(&progress.root) == dunce::simplified(root) && progress.phase == super::RefreshPhase::Complete) {
                        return Err(InitialScanError::Fatal("requested directory was not observed during the initial scan".into()));
                    }
                }
                if selected.revision == Revision(0) && selected.configured == Some(false) {
                    return Err(InitialScanError::Retry("indexer is temporarily unavailable".into()));
                }
                if let Some(failed) = status.progress.iter().find(|progress| dunce::simplified(&progress.root) == dunce::simplified(root) && progress.phase == super::RefreshPhase::Failed) {
                    return Err(InitialScanError::Fatal(format!("initial scan failed: {}", failed.message.as_deref().unwrap_or("see daemon logs"))));
                }
                if let Some((instance, generation, base, descriptor)) = &current {
                    let browse = directory.lock().map(|value| *value).unwrap_or_default();
                    if *base == cursor && task.is_empty() && navigation_due(browse, requested, &mut last, descriptor.epoch, Instant::now()) {
                        requested = Some(browse);
                        let request = super::PreviewDirectoryRequest { instance: instance.clone(), root: root.to_path_buf(), generation: *generation, epoch: descriptor.epoch, revision: descriptor.revision, directory: browse.directory, after: browse.after, before: browse.before, limit: super::MAX_QUERY_PAGE };
                        let client = client.clone();
                        let scope = scope.to_path_buf();
                        task.spawn(async move { let (request, page) = scoped_preview_page(&client, request, Some(&scope)).await; (request, browse, page) });
                    }
                }
            }
            event = stream.recv_deferred() => {
                match event.map_err(InitialScanError::api)? {
                    StreamEvent::Preview { instance, generation, base, root: preview_root, paged, problem, snapshot } if dunce::simplified(&preview_root) == dunce::simplified(root) && base == cursor => {
                        if current.as_ref().is_some_and(|(old_instance, old_generation, _, _)| old_instance == &instance && generation < *old_generation) { continue; }
                        if let Some(problem) = problem { publish(ForcedRefreshUpdate::Problem(problem)); }
                        if let Some(descriptor) = paged {
                            let changed = current.as_ref().is_none_or(|(old_instance, old_generation, old_base, old)| old_instance != &instance || *old_generation != generation || *old_base != base || old.epoch != descriptor.epoch);
                            if changed { task.abort_all(); reset_browse(Some(directory), &mut requested); last = None; publish(ForcedRefreshUpdate::Clear); }
                            current = Some((instance.clone(), generation, base, descriptor.clone()));
                            requested = None;
                            publish(ForcedRefreshUpdate::Paged { instance, root: preview_root, generation, descriptor, page: None, page_request: None });
                        } else if let Some(snapshot) = snapshot {
                            let snapshot = snapshot.into_snapshot().map_err(|error| InitialScanError::Fatal(error.to_string()))?;
                            if dunce::simplified(&snapshot.root().path) != dunce::simplified(root) { return Err(InitialScanError::Fatal("initial scan preview returned a different root".into())); }
                            publish(ForcedRefreshUpdate::Preview(snapshot));
                        } else { current = None; task.abort_all(); publish(ForcedRefreshUpdate::Clear); }
                    }
                    StreamEvent::Commit { commit } => {
                        if commit.revision != Revision(cursor.0.saturating_add(1)) { return Err(InitialScanError::Retry("initial scan stream has a revision gap".into())); }
                        stream.acknowledge(commit.revision).await.map_err(InitialScanError::api)?;
                        cursor = commit.revision;
                        current = None; task.abort_all(); publish(ForcedRefreshUpdate::Clear);
                    }
                    StreamEvent::CommitPaged { revision } => {
                        if revision != Revision(cursor.0.saturating_add(1)) { return Err(InitialScanError::Retry("initial scan stream has a revision gap".into())); }
                        stream.acknowledge(revision).await.map_err(InitialScanError::api)?;
                        cursor = revision;
                        current = None; task.abort_all(); publish(ForcedRefreshUpdate::Clear);
                    }
                    StreamEvent::Resnapshot { .. } => return Err(InitialScanError::Retry("initial scan stream lost its revision history".into())),
                    _ => {}
                }
            }
        }
    }
}

async fn stream_forced_refresh_inner(
    client: &Client,
    requested: &Path,
    mut publish: impl FnMut(ForcedRefreshUpdate),
    allow_paged: bool,
    directory: Option<Arc<Mutex<PreviewBrowse>>>,
    scope: Option<&Path>,
) -> Result<ForcedRefreshResult, String> {
    let result = stream_forced_refresh_attempt(
        client,
        requested,
        &mut publish,
        allow_paged,
        directory,
        scope,
    )
    .await;
    if result.is_err() {
        publish(ForcedRefreshUpdate::Clear);
    }
    result
}

async fn stream_forced_refresh_attempt(
    client: &Client,
    requested: &Path,
    mut publish: impl FnMut(ForcedRefreshUpdate),
    allow_paged: bool,
    directory: Option<Arc<Mutex<PreviewBrowse>>>,
    scope: Option<&Path>,
) -> Result<ForcedRefreshResult, String> {
    let mut cursor = client
        .status()
        .await
        .map_err(|error| error.to_string())?
        .watermark;
    let mut stream = client
        .subscribe_preview(cursor)
        .await
        .map_err(|error| error.to_string())?;
    let ticket = client
        .force_refresh(requested)
        .await
        .map_err(|error| error.to_string())?;
    let mut poll = tokio::time::interval(Duration::from_millis(250));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_preview_page = None;
    let mut latest_preview: Option<super::PreviewDescriptor> = None;
    let mut latest_root: Option<std::path::PathBuf> = None;
    let mut latest_base: Option<Revision> = None;
    let mut pending_preview: Option<StreamEvent> = None;
    let mut requested_directory: Option<PreviewBrowse> = None;
    let mut page_tasks: tokio::task::JoinSet<PreviewPageTask> = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = page_tasks.join_next(), if !page_tasks.is_empty() => {
                if let Some(Ok((request, browse, base, page))) = result
                    && preview_page_current(base, request.epoch, latest_base, latest_preview.as_ref())
                    && let Some(latest) = latest_preview.as_ref()
                    && matches_browse_request(directory.as_deref(), browse)
                {
                    if let Err(error) = &page
                        && let Some(message) = fatal_preview_page_error(error)
                    {
                        publish(ForcedRefreshUpdate::Clear);
                        return Err(message);
                    }
                    if let Some(page) = page.ok().flatten().filter(|page| super::bridge::proxy::valid_preview_page(&request, page)) {
                        if page.ancestors.iter().chain(&page.page.children).any(|entry| entry.entry.stale) {
                            return Err("forced refresh preview contains stale entries".into());
                        }
                        let mut descriptor = latest.clone();
                        descriptor.revision = request.revision;
                        publish(ForcedRefreshUpdate::Paged {
                            instance: request.instance, root: request.root,
                            generation: request.generation, descriptor, page: Some(page),
                            page_request: Some(browse),
                        });
                    } else {
                        // A failed or stale page is not a successful navigation.
                        // Retry the root on the next bounded polling interval.
                        requested_directory = None;
                        if browse != PreviewBrowse::default()
                            && let Some(selected) = &directory
                            && let Ok(mut selected) = selected.lock()
                            && *selected == browse
                        {
                            *selected = PreviewBrowse::default();
                            drop(selected);
                            publish(ForcedRefreshUpdate::Clear);
                            publish(ForcedRefreshUpdate::Problem("Scan preview page unavailable; returning to root".into()));
                        }
                    }
                }
            }
            _ = poll.tick() => {
                // Navigation must not wait for another scan publication: a
                // scan can pause while the user changes directory or page.
                let browse = directory.as_ref().and_then(|selected| selected.lock().ok().map(|v| *v)).unwrap_or_default();
                if allow_paged
                    && let (Some(paged), Some(root), Some(base)) = (&latest_preview, &latest_root, latest_base)
                    && navigation_due(browse, requested_directory, &mut last_preview_page, paged.epoch, Instant::now())
                {
                    page_tasks.abort_all();
                    requested_directory = Some(browse);
                    let request = super::PreviewDirectoryRequest {
                        instance: ticket.instance.clone(), root: root.clone(), generation: ticket.generation,
                        epoch: paged.epoch, revision: paged.revision,
                        directory: browse.directory, after: browse.after, before: browse.before,
                        limit: super::MAX_QUERY_PAGE,
                    };
                    let client = client.clone();
                    let scope = scope.map(Path::to_path_buf);
                    page_tasks.spawn(async move {
                        let (request, page) = scoped_preview_page(&client, request, scope.as_deref()).await;
                        (request, browse, base, page)
                    });
                }
                let status = client.force_refresh_status(&ticket).await.map_err(|error| {
                    publish(ForcedRefreshUpdate::Clear);
                    error.to_string()
                })?;
                if status.instance != ticket.instance || status.generation != ticket.generation
                    || dunce::simplified(&status.root) != dunce::simplified(requested) {
                    publish(ForcedRefreshUpdate::Clear);
                    return Err("forced refresh ticket no longer identifies the requested root".into());
                }
                match status.state {
                    ForceRefreshState::Pending => {}
                    ForceRefreshState::Failed { message } => {
                        publish(ForcedRefreshUpdate::Clear);
                        return Err(format!("forced refresh failed: {message}"));
                    }
                    ForceRefreshState::Complete { watermark } => {
                        if allow_paged {
                            let page = match client.directory(&super::DirectoryRequest {
                                root: status.root.clone(), directory: None, after: None,
                                before: None, limit: 1, watermark: Some(watermark),
                            }).await {
                                Ok(page) => page,
                                Err(error) => {
                                    publish(ForcedRefreshUpdate::Clear);
                                    return Err(format!("could not read the refreshed root: {error}"));
                                }
                            };
                            let counts = page.directory.entry.descendants;
                            let count = counts.files.saturating_add(counts.directories).saturating_add(1);
                            if count > u64::from(crate::index::MAX_SNAPSHOT_ENTRIES) {
                                if let Err(error) = verify_fresh_pages(client, &status.root, scope, watermark, &mut publish).await {
                                    publish(ForcedRefreshUpdate::Clear);
                                    return Err(error);
                                }
                                return Ok(ForcedRefreshResult::Paged { root: status.root, watermark });
                            }
                        }
                        let response = match client.snapshot(&status.root).await {
                            Ok(response) => response,
                            Err(super::Error::Response { ref code, .. }) if allow_paged && code == "index_limit" => {
                                if let Err(error) = verify_fresh_pages(client, &status.root, scope, watermark, &mut publish).await {
                                    publish(ForcedRefreshUpdate::Clear);
                                    return Err(error);
                                }
                                return Ok(ForcedRefreshResult::Paged { root: status.root, watermark });
                            }
                            Err(error) => return Err(error.to_string()),
                        };
                        if response.watermark < watermark {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("server returned a snapshot older than the completed refresh".into());
                        }
                        let snapshot = response.snapshot.ok_or_else(|| "completed refresh has no committed snapshot".to_owned())?
                            .into_snapshot().map_err(|error| error.to_string())?;
                        if dunce::simplified(&snapshot.root().path) != dunce::simplified(&status.root) {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("completed refresh returned a different root".into());
                        }
                        ensure_fresh_scope(&snapshot, scope)?;
                        return Ok(ForcedRefreshResult::Snapshot { snapshot, watermark: response.watermark });
                    }
                }
            }
            event = async {
                if pending_preview.as_ref().is_some_and(|event| deferred_preview_ready(event, cursor)) {
                    Ok(pending_preview.take().expect("ready preview exists"))
                } else {
                    stream.recv_deferred().await
                }
            } => {
                match event.map_err(|error| {
                    publish(ForcedRefreshUpdate::Clear);
                    format!("forced refresh stream disconnected: {error}")
                })? {
                    event if matches!(&event, StreamEvent::Preview { generation, instance, base, root, .. }
                        if *generation == ticket.generation && *instance == ticket.instance
                            && dunce::simplified(root) == dunce::simplified(requested)
                            && *base > cursor) => {
                        // The stream coalesces previews; retain at most one
                        // while its committed base is still in flight.
                        pending_preview = Some(event);
                    }
                    StreamEvent::Preview { generation, instance, base, root, snapshot, problem, paged }
                        if generation == ticket.generation && instance == ticket.instance
                            && dunce::simplified(&root) == dunce::simplified(requested)
                            && preview_base_visible(base, cursor) => {
                        // A later matching publication, including a clear,
                        // supersedes any earlier deferred frame.
                        pending_preview = None;
                        if let Some(problem) = problem { publish(ForcedRefreshUpdate::Problem(problem)); }
                        if let Some(paged) = paged {
                            if latest_preview.as_ref().is_some_and(|old| old.epoch != paged.epoch)
                                || latest_base.is_some_and(|old| old != base)
                            {
                                page_tasks.abort_all();
                                reset_browse(directory.as_deref(), &mut requested_directory);
                            }
                            let browse = directory.as_ref().and_then(|selected| selected.lock().ok().map(|v| *v)).unwrap_or_default();
                            let request = super::PreviewDirectoryRequest {
                                instance: instance.clone(), root: root.clone(), generation,
                                epoch: paged.epoch, revision: paged.revision,
                                directory: browse.directory,
                                after: browse.after, before: browse.before, limit: super::MAX_QUERY_PAGE,
                            };
                            if requested_directory != Some(browse) {
                                page_tasks.abort_all();
                            }
                            latest_preview = Some(paged.clone());
                            latest_root = Some(root.clone());
                            latest_base = Some(base);
                            if allow_paged && page_tasks.is_empty()
                                && admit_preview_page(&mut last_preview_page, paged.epoch, Instant::now()) {
                                requested_directory = Some(browse);
                                let client = client.clone();
                                let scope = scope.map(Path::to_path_buf);
                                page_tasks.spawn(async move {
                                    let (request, page) = scoped_preview_page(&client, request, scope.as_deref()).await;
                                    (request, browse, base, page)
                                });
                            }
                            publish(ForcedRefreshUpdate::Paged { instance, root, generation, descriptor: paged, page: None, page_request: None });
                            continue;
                        }
                        latest_preview = None;
                        latest_root = None;
                        latest_base = None;
                        page_tasks.abort_all();
                        reset_browse(directory.as_deref(), &mut requested_directory);
                        match snapshot {
                            Some(snapshot) => {
                                let snapshot = snapshot.into_snapshot().map_err(|error| error.to_string())?;
                                if dunce::simplified(&snapshot.root().path) != dunce::simplified(requested) {
                                    publish(ForcedRefreshUpdate::Clear);
                                    return Err("forced refresh preview returned a different root".into());
                                }
                                ensure_fresh_scope(&snapshot, scope)?;
                                publish(ForcedRefreshUpdate::Preview(snapshot));
                            }
                            None => publish(ForcedRefreshUpdate::Clear),
                        }
                    }
                    StreamEvent::Commit { commit } => {
                        if commit.revision != Revision(cursor.0.saturating_add(1)) {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("forced refresh stream has a revision gap".into());
                        }
                        stream.acknowledge(commit.revision).await.map_err(|error| error.to_string())?;
                        cursor = commit.revision;
                        publish(ForcedRefreshUpdate::Committed { watermark: cursor });
                    }
                    StreamEvent::CommitPaged { revision } => {
                        if revision != Revision(cursor.0.saturating_add(1)) {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("forced refresh stream has a revision gap".into());
                        }
                        // This consumer keeps no committed replica; the preview is a
                        // complete provisional snapshot fenced by the watermark.
                        stream.acknowledge(revision).await.map_err(|error| error.to_string())?;
                        cursor = revision;
                        publish(ForcedRefreshUpdate::Committed { watermark: cursor });
                    }
                    StreamEvent::Resnapshot { .. } => {
                        publish(ForcedRefreshUpdate::Clear);
                        return Err("forced refresh stream lost its revision history".into());
                    }
                    _ => {}
                }
            }
        }
    }
}

fn fatal_preview_page_error(error: &super::Error) -> Option<String> {
    match error {
        super::Error::Protocol(message) => Some(message.clone()),
        super::Error::Response {
            status: 401 | 403, ..
        } => Some(format!("scan preview access denied: {error}")),
        _ => None,
    }
}

pub(crate) async fn scoped_preview_page(
    client: &Client,
    mut request: super::PreviewDirectoryRequest,
    scope: Option<&Path>,
) -> (
    super::PreviewDirectoryRequest,
    Result<Option<super::PreviewDirectoryPage>, super::Error>,
) {
    let page = tokio::time::timeout(Duration::from_secs(5), async {
        if let Some(scope) = scope.filter(|scope| *scope != request.root) {
            if request.directory.is_none() {
                request.directory = client.resolve_preview_scope(&request, scope, 4096).await?;
                if request.directory.is_none() {
                    return Ok(None);
                }
            }
            let page = client.preview_directory(&request).await?;
            if !page.page.directory.entry.path.starts_with(scope) {
                return Err(super::Error::Protocol(
                    "preview directory escaped the requested scope".into(),
                ));
            }
            Ok(Some(page))
        } else {
            client.preview_directory(&request).await.map(Some)
        }
    })
    .await
    .unwrap_or(Err(super::Error::Timeout));
    (request, page)
}

/// Keep a preview bounded while allowing a small directory to span several
/// protocol pages. The first page remains usable if later pages become stale
/// or the extra time budget expires.
const PREVIEW_DISPLAY_LIMIT: usize = 2048;
const PREVIEW_EXTRA_PAGE_BUDGET: Duration = Duration::from_millis(250);

pub(crate) fn valid_preview_batch(
    request: &super::PreviewDirectoryRequest,
    page: &super::PreviewDirectoryPage,
) -> bool {
    let mut bounded = request.clone();
    bounded.limit = PREVIEW_DISPLAY_LIMIT as u32;
    super::bridge::proxy::valid_preview_page(&bounded, page)
}

pub(crate) async fn bounded_preview_page(
    client: &Client,
    request: super::PreviewDirectoryRequest,
    scope: Option<&Path>,
) -> (
    super::PreviewDirectoryRequest,
    Result<Option<super::PreviewDirectoryPage>, super::Error>,
) {
    let (request, result) = scoped_preview_page(client, request, scope).await;
    let mut page = match result {
        Ok(Some(page)) if super::bridge::proxy::valid_preview_page(&request, &page) => page,
        Ok(Some(_)) => {
            return (
                request,
                Err(super::Error::Protocol("invalid preview page".into())),
            );
        }
        other => return (request, other),
    };
    let extra = tokio::time::timeout(PREVIEW_EXTRA_PAGE_BUDGET, async {
        while page.page.children.len() < PREVIEW_DISPLAY_LIMIT {
            let Some(after) = page.page.next else { break };
            let mut next = request.clone();
            next.directory = Some(page.page.directory.entry.id);
            next.after = Some(after);
            next.before = None;
            next.limit = super::MAX_QUERY_PAGE
                .min((PREVIEW_DISPLAY_LIMIT - page.page.children.len()) as u32);
            let incoming = match client.preview_directory(&next).await {
                Ok(incoming) => incoming,
                // A revision may expire during a live scan. Retain the
                // already verified page and report its remaining cursor.
                Err(error) if error.watermark_changed() => break,
                Err(error) => return Err(error),
            };
            if !super::bridge::proxy::valid_preview_page(&next, &incoming)
                || incoming.page.directory != page.page.directory
                || incoming.ancestors != page.ancestors
                || incoming.page.reference_at != page.page.reference_at
            {
                return Err(super::Error::Protocol("inconsistent preview pages".into()));
            }
            page.page.next = incoming.page.next;
            page.page.children.extend(incoming.page.children);
        }
        Ok(())
    })
    .await;
    if let Ok(Err(error)) = extra {
        return (request, Err(error));
    }
    (request, Ok(Some(page)))
}

async fn verify_fresh_pages(
    client: &Client,
    root: &Path,
    scope: Option<&Path>,
    watermark: Revision,
    publish: &mut impl FnMut(ForcedRefreshUpdate),
) -> Result<(), String> {
    if verify_fresh_pinned(client, root, scope, watermark, publish).await? {
        return Ok(());
    }
    verify_fresh_revision_pages(client, root, scope, watermark, publish).await
}

async fn verify_fresh_revision_pages(
    client: &Client,
    root: &Path,
    scope: Option<&Path>,
    watermark: Revision,
    publish: &mut impl FnMut(ForcedRefreshUpdate),
) -> Result<(), String> {
    let root_page = client
        .directory(&super::DirectoryRequest {
            root: root.to_owned(),
            directory: None,
            after: None,
            before: None,
            limit: 1,
            watermark: Some(watermark),
        })
        .await
        .map_err(|error| format!("could not verify the refreshed root: {error}"))?;
    let indexed_root = &root_page.directory.entry;
    if root_page.watermark != watermark
        || indexed_root.parent.is_some()
        || indexed_root.kind != crate::snapshot::EntryKind::Directory
        || dunce::simplified(&indexed_root.path) != dunce::simplified(root)
    {
        return Err("refreshed index returned a different root or revision".into());
    }
    let root = indexed_root.path.as_path();
    let visible = match scope {
        Some(scope) => crate::query::scope_in_root(scope, root)
            .ok_or("requested scope is outside the refreshed root")?,
        None => root.to_owned(),
    };
    let mut after = None;
    let mut saw_root = false;
    let mut saw_scope = false;
    let mut checked = 0u64;
    let mut last_report = std::time::Instant::now();
    loop {
        let page = client
            .query(&super::QueryRequest {
                root: root.to_owned(),
                watermark: Some(watermark),
                query: super::Query::Page {
                    after,
                    limit: super::MAX_QUERY_PAGE,
                    filter: super::PageFilter::All,
                },
            })
            .await
            .map_err(|error| format!("could not verify the refreshed index: {error}"))?;
        if page.watermark != watermark || page.entries.len() > super::MAX_QUERY_PAGE as usize {
            return Err("refreshed index changed during verification".into());
        }
        if page
            .entries
            .windows(2)
            .any(|pair| pair[0].entry.id >= pair[1].entry.id)
            || page
                .entries
                .first()
                .is_some_and(|entry| after.is_some_and(|id| entry.entry.id <= id))
        {
            return Err("refreshed index returned entries out of order".into());
        }
        for indexed in &page.entries {
            let entry = &indexed.entry;
            if entry.stale && (entry.path.starts_with(&visible) || visible.starts_with(&entry.path))
            {
                return Err(
                    "refresh retained stale entries; a refreshed-only view is unavailable".into(),
                );
            }
            if !entry.path.starts_with(root) {
                return Err("refreshed index returned an entry outside the requested root".into());
            }
            if entry.parent.is_none() && dunce::simplified(&entry.path) == dunce::simplified(root) {
                saw_root = true;
            }
            if entry.path == visible && entry.kind == crate::snapshot::EntryKind::Directory {
                saw_scope = true;
            }
        }
        checked = checked.saturating_add(page.entries.len() as u64);
        if last_report.elapsed() >= Duration::from_millis(500) {
            publish(ForcedRefreshUpdate::Verifying { checked });
            last_report = std::time::Instant::now();
        }
        let Some(next) = page.next else {
            break;
        };
        if page
            .entries
            .last()
            .is_none_or(|entry| entry.entry.id != next)
            || after.is_some_and(|previous| next <= previous)
        {
            return Err("refreshed index returned an invalid page cursor".into());
        }
        after = Some(next);
    }
    if !saw_root || !saw_scope {
        return Err("completed refresh has no committed root or requested directory".into());
    }
    Ok(())
}

/// A newer service can hold a bounded, expiring read session across steps.
/// Return false only when the service does not implement this endpoint.
async fn verify_fresh_pinned(
    client: &Client,
    root: &Path,
    scope: Option<&Path>,
    watermark: Revision,
    publish: &mut impl FnMut(ForcedRefreshUpdate),
) -> Result<bool, String> {
    use super::freshness_session::{Close, Start, Step};
    let started = match client
        .freshness_start(&Start {
            root: root.to_owned(),
            scope: scope.map(Path::to_owned),
            watermark,
        })
        .await
    {
        Ok(started) => started,
        Err(super::Error::Response {
            status: 404,
            ref code,
            ..
        }) if code == "http_error" => return Ok(false),
        Err(error) => {
            return Err(format!(
                "could not start refreshed index verification: {error}"
            ));
        }
    };
    if started.watermark != watermark
        || started.session.len() != 32
        || !started.session.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("server returned an invalid freshness session".into());
    }
    let acknowledged = freshness_scope_ack(root, scope, started.scope.as_deref());
    if !matches!(acknowledged, Ok(true)) {
        // Older servers ignore unknown request fields. Close their unscoped
        // session and fall back to revision-fenced pages.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            client.freshness_close(&Close {
                session: started.session,
            }),
        )
        .await;
        return acknowledged;
    }
    let result = async {
        let mut ordinal = 0u64;
        let mut checked = 0u64;
        let mut last_report = Instant::now();
        loop {
            let progress = client
                .freshness_step(&Step {
                    session: started.session.clone(),
                    ordinal,
                })
                .await
                .map_err(|error| format!("could not verify the refreshed index: {error}"))?;
            if progress.watermark != watermark
                || progress.checked < checked
                || progress.checked.saturating_sub(checked) > 4096
                || (!progress.finished && progress.checked == checked)
            {
                return Err("server returned invalid freshness progress".to_owned());
            }
            checked = progress.checked;
            if last_report.elapsed() >= Duration::from_millis(500) {
                publish(ForcedRefreshUpdate::Verifying { checked });
                last_report = Instant::now();
            }
            if progress.finished {
                if checked == 0 {
                    return Err("completed refresh has no committed root".to_owned());
                }
                break Ok(true);
            }
            ordinal = ordinal.checked_add(1).ok_or("too many freshness steps")?;
        }
    }
    .await;
    // If the caller cancels during a request, the service reaps the session.
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        client.freshness_close(&Close {
            session: started.session,
        }),
    )
    .await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ops::ControlFlow, path::PathBuf, sync::Arc, time::SystemTime};

    #[test]
    fn forced_preview_surfaces_denied_access_but_retries_expired_pages() {
        let response = |status, code: &str| super::super::Error::Response {
            status,
            code: code.into(),
            message: "server message".into(),
        };
        for status in [401, 403] {
            let message = fatal_preview_page_error(&response(status, "denied")).unwrap();
            assert!(message.contains("scan preview access denied"));
            assert!(message.contains("server message"));
        }
        assert!(fatal_preview_page_error(&response(409, "watermark_changed")).is_none());
        assert!(fatal_preview_page_error(&super::super::Error::Timeout).is_none());
    }
    struct NoRefresh;
    impl super::super::Refresh for NoRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn request(&self, _: &Path) -> super::super::RefreshReply {
            super::super::RefreshReply::Busy
        }
    }

    #[tokio::test]
    async fn missing_final_snapshot_clears_a_published_forced_preview() {
        use crate::{
            daemon::Preview, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
        };
        use std::sync::Mutex;
        struct Held {
            root: PathBuf,
            completion: Mutex<Option<super::super::ReconcileCompletion>>,
        }
        impl super::super::Refresh for Held {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &Path) -> super::super::RefreshReply {
                super::super::RefreshReply::Fresh
            }
            fn force(
                &self,
                _: &Path,
                completion: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                *self.completion.lock().unwrap() = Some(completion);
                Some(1)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("fresh"), b"data").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let snapshot = NativeSnapshotProvider.open(&root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let refresh = Arc::new(Held {
            root: root.clone(),
            completion: Mutex::new(None),
        });
        let api = super::super::Api::new(index, refresh.clone()).unwrap();
        let client = Client::in_process(api.clone());
        let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
        let requested = root.clone();
        let task = tokio::spawn(async move {
            stream_forced_refresh(&client, &requested, |update| match update {
                ForcedRefreshUpdate::Preview(_) => {
                    let _ = send.send("preview");
                }
                ForcedRefreshUpdate::Clear => {
                    let _ = send.send("clear");
                }
                _ => {}
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while refresh.completion.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        api.preview(Preview::Snapshot {
            generation: 1,
            base: Revision(0),
            root,
            snapshot,
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), recv.recv())
                .await
                .unwrap(),
            Some("preview")
        );
        refresh
            .completion
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Ok(()))
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert_eq!(recv.recv().await, Some("clear"));
    }

    #[tokio::test]
    async fn forced_paged_preview_rejects_stale_entries() {
        use crate::{daemon::Preview, scan::ScanEvent};
        use std::sync::Mutex;
        struct Held {
            root: PathBuf,
            completion: Mutex<Option<super::super::ReconcileCompletion>>,
        }
        impl super::super::Refresh for Held {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &Path) -> super::super::RefreshReply {
                super::super::RefreshReply::Fresh
            }
            fn force(
                &self,
                _: &Path,
                completion: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                *self.completion.lock().unwrap() = Some(completion);
                Some(1)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("file");
        std::fs::write(&file, b"data").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let file = root.join("file");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let refresh = Arc::new(Held {
            root: root.clone(),
            completion: Mutex::new(None),
        });
        let api = super::super::Api::new(index, refresh.clone()).unwrap();
        let client = Client::in_process(api.clone());
        let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
        let requested = root.clone();
        let task = tokio::spawn(async move {
            stream_forced_refresh_paged(&client, &requested, |update| match update {
                ForcedRefreshUpdate::Paged { page: Some(_), .. } => {
                    let _ = send.send("page");
                }
                ForcedRefreshUpdate::Clear => {
                    let _ = send.send("clear");
                }
                _ => {}
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while refresh.completion.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        for path in [&root, &file] {
            let (observation, issues) = crate::scan::observe_file(path).unwrap();
            assert!(issues.is_empty());
            preview.accept(ScanEvent::Observed(&observation)).unwrap();
        }
        preview.mark_stale(&file).unwrap();
        api.preview(Preview::Paged(preview.publish(1, Revision(0)).unwrap()));
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let Err(error) = result else {
            panic!("stale preview was accepted");
        };
        assert!(error.contains("stale"), "{error}");
        assert_eq!(recv.recv().await, Some("clear"));
        assert!(recv.try_recv().is_err());
    }

    #[tokio::test]
    async fn completed_forced_refresh_rejects_retained_stale_entries() {
        struct Completed(PathBuf);
        impl super::super::Refresh for Completed {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> super::super::RefreshReply {
                super::super::RefreshReply::Fresh
            }
            fn force(
                &self,
                _: &Path,
                completion: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                completion.send(Ok(())).unwrap();
                Some(1)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("selected")).unwrap();
        std::fs::write(root.join("selected").join("fresh"), b"new").unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        index
            .commit_revision(&[crate::index::Update::changes(
                root.clone(),
                revision,
                vec![crate::index::Change::MarkStale {
                    path: root.join("file"),
                    at: SystemTime::now(),
                }],
            )])
            .unwrap();
        let api = super::super::Api::new(index.clone(), Arc::new(Completed(root.clone()))).unwrap();
        let client = Client::in_process(api);
        let mut cleared = false;
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            stream_forced_refresh(&client, &root, |update| {
                if matches!(update, ForcedRefreshUpdate::Clear) {
                    cleared = true;
                }
            }),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.contains("stale"), "{error}");
        assert!(cleared);
        let selected = root.join("selected");
        let scoped = tokio::time::timeout(
            Duration::from_secs(5),
            stream_forced_refresh_browsing(
                &client,
                &root,
                Arc::new(std::sync::Mutex::new(PreviewBrowse::default())),
                &selected,
                |_| {},
            ),
        )
        .await
        .unwrap();
        assert!(matches!(scoped, Ok(ForcedRefreshResult::Snapshot { .. })));
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        index
            .commit_revision(&[crate::index::Update::changes(
                root.clone(),
                revision,
                vec![crate::index::Change::MarkStale {
                    path: selected.clone(),
                    at: SystemTime::now(),
                }],
            )])
            .unwrap();
        let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
        assert!(ensure_fresh_scope(&snapshot, Some(&selected.join("fresh"))).is_err());
    }

    #[tokio::test]
    async fn paged_freshness_rejects_stale_entries_and_changed_watermarks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("selected")).unwrap();
        std::fs::write(root.join("selected").join("fresh"), b"fresh").unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let first = index.commit_revision(&[scan]).unwrap().unwrap();
        let client =
            Client::in_process(super::super::Api::new(index.clone(), Arc::new(NoRefresh)).unwrap());
        verify_fresh_pages(&client, &root, None, first, &mut |_| {})
            .await
            .unwrap();
        let root_revision = index.read().unwrap().root_revision(&root).unwrap();
        let stale = crate::index::Update::changes(
            root.clone(),
            root_revision,
            vec![crate::index::Change::MarkStale {
                path: root.join("file"),
                at: SystemTime::now(),
            }],
        );
        let second = index.commit_revision(&[stale]).unwrap().unwrap();
        assert!(
            verify_fresh_pages(&client, &root, None, first, &mut |_| {})
                .await
                .is_err()
        );
        assert!(
            verify_fresh_pages(&client, &root, None, second, &mut |_| {})
                .await
                .unwrap_err()
                .contains("stale")
        );
        let selected = root.join("selected");
        verify_fresh_pages(&client, &root, Some(&selected), second, &mut |_| {})
            .await
            .unwrap();
        verify_fresh_revision_pages(&client, &root, Some(&selected), second, &mut |_| {})
            .await
            .unwrap();
        assert!(
            verify_fresh_pages(
                &client,
                &root,
                Some(&temp.path().join("outside")),
                second,
                &mut |_| {}
            )
            .await
            .is_err()
        );
        let root_revision = index.read().unwrap().root_revision(&root).unwrap();
        let stale_selected = crate::index::Update::changes(
            root.clone(),
            root_revision,
            vec![crate::index::Change::MarkStale {
                path: selected.clone(),
                at: SystemTime::now(),
            }],
        );
        let third = index.commit_revision(&[stale_selected]).unwrap().unwrap();
        assert!(
            verify_fresh_pages(&client, &root, Some(&selected), third, &mut |_| {})
                .await
                .unwrap_err()
                .contains("stale")
        );
        assert!(
            verify_fresh_revision_pages(&client, &root, Some(&selected), third, &mut |_| {})
                .await
                .unwrap_err()
                .contains("stale")
        );
    }

    #[tokio::test]
    async fn older_unscoped_service_uses_revision_checked_fallback() {
        use axum::{Json, Router, routing::post};
        use std::sync::atomic::{AtomicBool, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("selected")).unwrap();
        std::fs::write(root.join("selected").join("fresh"), b"fresh").unwrap();
        std::fs::write(root.join("stale"), b"old").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let stale = crate::index::Update::changes(
            root.clone(),
            revision,
            vec![crate::index::Change::MarkStale {
                path: root.join("stale"),
                at: SystemTime::now(),
            }],
        );
        let revision = index.commit_revision(&[stale]).unwrap().unwrap();
        let api = super::super::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let sent_scope = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let seen = sent_scope.clone();
        let close_seen = closed.clone();
        let routes = Router::new()
            .route(
                "/v2/freshness/start",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.store(body.get("scope").is_some(), Ordering::Release);
                        Json(
                            serde_json::json!({"session": "a".repeat(32), "watermark": revision.0}),
                        )
                    }
                }),
            )
            .route(
                "/v2/freshness/close",
                post(move || {
                    let close_seen = close_seen.clone();
                    async move {
                        close_seen.store(true, Ordering::Release);
                        Json(true)
                    }
                }),
            )
            .fallback_service(api.routes(None));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        verify_fresh_pages(
            &client,
            &root,
            Some(&root.join("selected")),
            revision,
            &mut |_| {},
        )
        .await
        .unwrap();
        assert!(sent_scope.load(Ordering::Acquire));
        assert!(closed.load(Ordering::Acquire));
        server.abort();
    }
}
