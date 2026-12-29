//! Worker-owned staged mixed cleanup review. No filesystem, SQLite or HTTP
//! operations are performed on the terminal thread.
use super::{
    IndexedCleanupReview, IndexedPage, IndexedPageDirection, IndexedPageKind, IndexedReviewEvent,
    IndexedReviewRow,
};
use crate::{
    api::{Client, SelectionAppend, SelectionPageRequest, SelectionSession, SelectionStart},
    cleanup::{
        CleanupMode, IndexedDockerMarks, IndexedEvidence, IndexedMarks, IndexedReview,
        IndexedReviewUnion, IndexedScopeMarks, IndexedUnionResults, MixedIndexedResults,
        MixedIndexedReview, NativeCleanupRoot, normalize_indexed_scopes,
    },
    docker::{DockerEngine, DockerObject},
    index::{
        Revision,
        selection::{InventoryEntry, SelectionResult},
    },
    snapshot::{Bytes, EntryId, ObjectId},
    util::sort::SortOrder,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use tokio::sync::watch;

const LIMIT: u32 = 128;
pub type RefreshCallback = Box<dyn FnMut(&Path) -> Result<(), String> + Send>;

/// Reconcile a locally mutated indexed root through the API writer.
///
/// The review worker already owns a Tokio runtime, so the synchronous cleanup
/// callback uses a separate thread and runtime instead of nesting `block_on`.
/// A still-running reconciliation remains an error for the caller to surface.
pub fn indexed_refresh_callback(client: Client) -> RefreshCallback {
    Box::new(move |root| {
        let client = client.clone();
        let root = root.to_owned();
        thread::Builder::new()
            .name("zdirstat-cleanup-refresh".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime
                    .block_on(client.reconcile_after_mutation(&root))
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| error.to_string())?
            .join()
            .map_err(|_| "cleanup refresh thread panicked".to_owned())?
    })
}
#[cfg(test)]
type TestRemove =
    Box<dyn FnMut(&crate::docker::DockerObjectRef) -> crate::cleanup::CleanupOutcome + Send>;

pub struct MixedWorkerConfig {
    pub directory: PathBuf,
    pub client: Client,
    pub session: SelectionSession,
    pub summary: SelectionResult,
    pub local_root: Option<NativeCleanupRoot>,
    pub docker: IndexedDockerMarks,
    pub engine: DockerEngine,
    pub refresh: RefreshCallback,
    pub reason: Box<dyn Fn(&InventoryEntry) -> String + Send>,
    #[cfg(test)]
    pub test_remove: Option<TestRemove>,
    #[cfg(test)]
    pub test_probe: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

/// Frozen disk-backed marks, or an already-owned in-memory selection.
pub enum MixedDockerInput {
    Frozen(IndexedDockerMarks),
    Owned(Vec<DockerObject>),
}

/// Owned marks and Docker objects are moved to the worker before staging.
pub struct UnstagedMixedWorkerConfig {
    pub directory: PathBuf,
    pub client: Client,
    pub marks: IndexedMarks,
    pub root_identity: Option<ObjectId>,
    pub local_root: Option<NativeCleanupRoot>,
    pub docker: MixedDockerInput,
    pub expected_docker: u64,
    pub engine: DockerEngine,
    pub refresh: RefreshCallback,
    pub reason: Box<dyn Fn(&InventoryEntry) -> String + Send>,
    #[cfg(test)]
    pub test_remove: Option<TestRemove>,
    #[cfg(test)]
    pub test_probe: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

/// Multiple frozen source stores. Each authorized root requires its own
/// independently established local provenance; one root never authorizes another.
pub struct UnstagedUnionWorkerConfig {
    pub directory: PathBuf,
    pub client: Client,
    pub scopes: Vec<IndexedScopeMarks>,
    pub authorized_local_roots: Vec<NativeCleanupRoot>,
    pub docker: MixedDockerInput,
    pub expected_docker: u64,
    pub engine: DockerEngine,
    pub refresh: RefreshCallback,
    #[cfg(test)]
    pub test_remove: Option<TestRemove>,
    #[cfg(test)]
    pub test_sessions: Option<std::sync::Arc<std::sync::Mutex<Vec<SelectionSession>>>>,
    #[cfg(test)]
    pub test_stage_probe: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub test_execution_probe: Option<std::sync::Arc<dyn Fn(Option<usize>) + Send + Sync>>,
}

pub enum MixedWorkerReply {
    Scanning,
    Ready(Box<IndexedCleanupReview>),
    Page(IndexedPage),
    Mode {
        review_id: u64,
        request_id: u64,
        mode: CleanupMode,
        estimate: Bytes,
    },
    Results {
        review_id: u64,
        request_id: u64,
        execution_error: Option<String>,
        refresh_error: Option<String>,
        docker_error: Option<String>,
        close_error: Option<String>,
    },
    Failed {
        request: Option<IndexedReviewEvent>,
        error: String,
    },
    Closed {
        error: Option<String>,
    },
}

/// Dropping or cancelling signals shutdown; the detached worker performs the
/// session close. Never join it from the terminal event loop.
pub struct MixedReviewWorker {
    jobs: mpsc::Sender<IndexedReviewEvent>,
    replies: mpsc::Receiver<MixedWorkerReply>,
    cancel: watch::Sender<bool>,
    #[cfg(test)]
    phase: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

/// A one-way signal that can be held by a proof feed independently of the UI.
#[derive(Clone)]
pub struct CleanupProofInvalidator(watch::Sender<bool>);

impl CleanupProofInvalidator {
    pub fn invalidate(&self) {
        self.0.send_replace(true);
    }
}

impl MixedReviewWorker {
    pub fn proof_invalidator(&self) -> CleanupProofInvalidator {
        CleanupProofInvalidator(self.cancel.clone())
    }
    pub fn start_from_scopes(config: UnstagedUnionWorkerConfig) -> io::Result<Self> {
        let (jobs, requests) = mpsc::channel();
        let (send, replies) = mpsc::channel();
        let (cancel, cancelled) = watch::channel(false);
        #[cfg(test)]
        let phase = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        #[cfg(test)]
        let worker_phase = phase.clone();
        thread::Builder::new()
            .name("zdirstat-union-review".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = send.send(MixedWorkerReply::Failed {
                            request: None,
                            error: error.to_string(),
                        });
                        return;
                    }
                };
                runtime.block_on(run_union(
                    config,
                    requests,
                    send,
                    cancelled,
                    #[cfg(test)]
                    worker_phase,
                ));
            })?;
        Ok(Self {
            jobs,
            replies,
            cancel,
            #[cfg(test)]
            phase,
        })
    }
    /// A nonempty filesystem union is required. Docker-only selections use the
    /// existing provider review; no filesystem provenance is inferred for them.
    pub fn start_from_marks(config: UnstagedMixedWorkerConfig) -> io::Result<Self> {
        Self::start_from_marks_inner(config, None)
    }

    /// Capture native root evidence on the worker thread. The host must pass a
    /// path only after establishing that the indexed source is local; an API
    /// endpoint or a matching path alone does not establish provenance.
    pub fn start_from_local_marks(
        config: UnstagedMixedWorkerConfig,
        local_root: PathBuf,
    ) -> io::Result<Self> {
        Self::start_from_marks_inner(config, Some(local_root))
    }

    fn start_from_marks_inner(
        mut config: UnstagedMixedWorkerConfig,
        local_root: Option<PathBuf>,
    ) -> io::Result<Self> {
        let (jobs, requests) = mpsc::channel();
        let (send, replies) = mpsc::channel();
        let (cancel, mut cancelled) = watch::channel(false);
        #[cfg(test)]
        let phase = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        #[cfg(test)]
        let worker_phase = phase.clone();
        thread::Builder::new()
            .name("zdirstat-mixed-review".into())
            .spawn(move || {
                if *cancelled.borrow() {
                    let _ = send.send(MixedWorkerReply::Closed { error: None });
                    return;
                }
                if let Some(path) = local_root {
                    #[cfg(test)]
                    worker_phase.store(7, std::sync::atomic::Ordering::Relaxed);
                    match NativeCleanupRoot::capture(&path) {
                        Ok(root) => config.local_root = Some(root),
                        Err(error) => {
                            let _ = send.send(MixedWorkerReply::Failed {
                                request: None,
                                error: format!("local cleanup root could not be verified: {error}"),
                            });
                            return;
                        }
                    }
                }
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = send.send(MixedWorkerReply::Failed {
                            request: None,
                            error: error.to_string(),
                        });
                        return;
                    }
                };
                runtime.block_on(async move {
                    #[cfg(test)]
                    worker_phase.store(3, std::sync::atomic::Ordering::Relaxed);
                    match stage(config, &send, &mut cancelled).await {
                        Ok(Some((config, marks))) => {
                            run(
                                config,
                                Some(marks),
                                requests,
                                send,
                                cancelled,
                                #[cfg(test)]
                                worker_phase,
                            )
                            .await
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = send.send(MixedWorkerReply::Failed {
                                request: None,
                                error,
                            });
                        }
                    }
                });
            })?;
        Ok(Self {
            jobs,
            replies,
            cancel,
            #[cfg(test)]
            phase,
        })
    }

    pub fn start(config: MixedWorkerConfig) -> io::Result<Self> {
        let (jobs, requests) = mpsc::channel();
        let (send, replies) = mpsc::channel();
        let (cancel, cancelled) = watch::channel(false);
        #[cfg(test)]
        let phase = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        #[cfg(test)]
        let worker_phase = phase.clone();
        thread::Builder::new()
            .name("zdirstat-mixed-review".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = send.send(MixedWorkerReply::Failed {
                            request: None,
                            error: error.to_string(),
                        });
                        return;
                    }
                };
                runtime.block_on(run(
                    config,
                    None,
                    requests,
                    send,
                    cancelled,
                    #[cfg(test)]
                    worker_phase,
                ));
            })?;
        Ok(Self {
            jobs,
            replies,
            cancel,
            #[cfg(test)]
            phase,
        })
    }
    pub fn submit(&self, event: IndexedReviewEvent) -> io::Result<()> {
        self.jobs.send(event).map_err(io::Error::other)
    }
    pub fn try_reply(&self) -> io::Result<Option<MixedWorkerReply>> {
        match self.replies.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }
    pub fn cancel(&self) {
        let _ = self.cancel.send(true);
        let _ = self.jobs.send(IndexedReviewEvent::Close);
    }

    /// Invalidate pending destructive work while retaining any started
    /// operation's results for paging until the user explicitly closes them.
    pub fn invalidate(&self) {
        let _ = self.cancel.send(true);
        let _ = self.jobs.send(IndexedReviewEvent::Redraw);
    }
    #[cfg(test)]
    pub(crate) fn test_phase(&self) -> &'static str {
        match self.phase.load(std::sync::atomic::Ordering::Relaxed) {
            1 => "normalizing scopes",
            2 => "freezing Docker marks",
            3 => "staging selection",
            4 => "loading evidence",
            5 => "estimating reclaim",
            6 => "ready",
            7 => "capturing local root",
            8 => "creating Docker mark store",
            9 => "appending Docker marks",
            10 => "freezing complete Docker store",
            _ => "starting",
        }
    }
}
impl Drop for MixedReviewWorker {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Cursor {
    kind: IndexedPageKind,
    offset: u64,
    first: Option<EntryId>,
    last: Option<EntryId>,
    len: u64,
}

async fn run(
    mut config: MixedWorkerConfig,
    reason_store: Option<IndexedMarks>,
    requests: mpsc::Receiver<IndexedReviewEvent>,
    replies: mpsc::Sender<MixedWorkerReply>,
    mut cancelled: watch::Receiver<bool>,
    #[cfg(test)] phase: std::sync::Arc<std::sync::atomic::AtomicU8>,
) {
    #[cfg(test)]
    phase.store(4, std::sync::atomic::Ordering::Relaxed);
    let evidence = IndexedEvidence::from_session_cancellable_with_source_measurements(
        &config.directory,
        &config.client,
        &config.session,
        &config.summary,
        config.local_root.is_none(),
        || {
            let _ = replies.send(MixedWorkerReply::Scanning);
        },
        async {
            if !*cancelled.borrow() {
                let _ = cancelled.changed().await;
            }
        },
    )
    .await;
    let evidence = match evidence {
        Ok(Some(evidence)) => evidence,
        Ok(None) => {
            let _ = replies.send(MixedWorkerReply::Closed { error: None });
            return;
        }
        Err(error) => {
            let _ = replies.send(MixedWorkerReply::Failed {
                request: None,
                error: error.to_string(),
            });
            return;
        }
    };
    let revision = config.summary.watermark;
    let result = IndexedReview::new(evidence, revision, config.local_root.as_ref())
        .and_then(|plan| MixedIndexedReview::new(plan, config.docker));
    let mut plan = match result {
        Ok(plan) => Some(plan),
        Err(error) => {
            let _ = replies.send(MixedWorkerReply::Failed {
                request: None,
                error: error.to_string(),
            });
            close(&config.client, &config.session, &replies).await;
            return;
        }
    };
    #[cfg(test)]
    let probe = config.test_probe.clone();
    let is_cancelled = || {
        #[cfg(test)]
        if let Some(probe) = &probe {
            probe();
        }
        *cancelled.borrow()
    };
    if plan.as_ref().is_some_and(|plan| {
        let scope = plan.filesystem();
        scope.is_locally_verified() && scope.evidence().has_missing_allocations().unwrap_or(false)
    }) {
        let _ = replies.send(MixedWorkerReply::Scanning);
    }
    #[cfg(test)]
    phase.store(5, std::sync::atomic::Ordering::Relaxed);
    let estimate = plan
        .as_ref()
        .and_then(|p| {
            p.filesystem()
                .preview_estimate_with_limit(&is_cancelled, 15)
                .ok()
        })
        .unwrap_or(Bytes::Unknown);
    if *cancelled.borrow() {
        close(&config.client, &config.session, &replies).await;
        return;
    }
    let widget = IndexedCleanupReview::from_mixed_plan(plan.as_ref().unwrap(), estimate);
    let widget = match widget {
        Ok(widget) => widget,
        Err(error) => {
            let _ = replies.send(MixedWorkerReply::Failed {
                request: None,
                error: error.to_string(),
            });
            close(&config.client, &config.session, &replies).await;
            return;
        }
    };
    let review_id = widget.review_id();
    #[cfg(test)]
    phase.store(6, std::sync::atomic::Ordering::Relaxed);
    if replies
        .send(MixedWorkerReply::Ready(Box::new(widget)))
        .is_err()
    {
        close(&config.client, &config.session, &replies).await;
        return;
    }
    let mut results: Option<MixedIndexedResults> = None;
    let mut cursor = None;
    let mut review_sort = SortOrder::SelectedFirst;
    let mut last_request = None;
    let mut session_open = true;
    while let Ok(request) = requests.recv() {
        if *cancelled.borrow() && results.is_none() {
            break;
        }
        let identity = match request {
            IndexedReviewEvent::Page {
                review_id,
                request_id,
                ..
            }
            | IndexedReviewEvent::Mode {
                review_id,
                request_id,
                ..
            }
            | IndexedReviewEvent::Confirm {
                review_id,
                request_id,
                ..
            } => Some((review_id, request_id)),
            _ => None,
        };
        if let Some((id, sequence)) = identity {
            if id != review_id || last_request.is_some_and(|old| sequence <= old) {
                let _ = replies.send(MixedWorkerReply::Failed {
                    request: Some(request),
                    error: "stale mixed review request".into(),
                });
                continue;
            }
            last_request = Some(sequence);
        }
        match request {
            IndexedReviewEvent::Close => break,
            IndexedReviewEvent::Page {
                review_id: id,
                request_id,
                kind,
                direction,
            } if id == review_id => {
                let direction = if let IndexedPageDirection::Sort(order) = direction {
                    review_sort = order;
                    IndexedPageDirection::First
                } else {
                    direction
                };
                match make_page(
                    plan.as_ref(),
                    results.as_ref(),
                    &config.reason,
                    reason_store.as_ref(),
                    revision,
                    id,
                    request_id,
                    kind,
                    direction,
                    cursor.as_ref(),
                    review_sort,
                ) {
                    Ok((page, next)) => {
                        cursor = Some(next);
                        if replies.send(MixedWorkerReply::Page(page)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = replies.send(MixedWorkerReply::Failed {
                            request: Some(request),
                            error: error.to_string(),
                        });
                    }
                }
            }
            IndexedReviewEvent::Mode {
                review_id: id,
                request_id,
                mode,
            } if id == review_id && plan.is_some() => {
                let changed = plan.take().unwrap().with_mode(mode);
                // The selected objects and their allocation evidence are unchanged.
                // Confirmation still revalidates the frozen manifest before mutation.
                if *cancelled.borrow() {
                    break;
                }
                plan = Some(changed);
                let _ = replies.send(MixedWorkerReply::Mode {
                    review_id: id,
                    request_id,
                    mode,
                    estimate,
                });
            }
            IndexedReviewEvent::Confirm {
                review_id: id,
                request_id,
                mode,
            } if id == review_id
                && plan.as_ref().is_some_and(|p| p.filesystem().mode() == mode) =>
            {
                let current = plan.take().unwrap();
                match current.confirm_cancellable(mode.confirmation(), &is_cancelled) {
                    Err(_) if *cancelled.borrow() => break,
                    Err(rejected) => {
                        plan = Some(*rejected);
                        let _ = replies.send(MixedWorkerReply::Failed {
                            request: Some(request),
                            error: "mixed review failed revalidation".into(),
                        });
                    }
                    Ok(_) if *cancelled.borrow() => break,
                    Ok(confirmed) => {
                        let mut signal = cancelled.clone();
                        let wait_cancel = async move {
                            if !*signal.borrow() {
                                let _ = signal.changed().await;
                            }
                        };
                        #[cfg(test)]
                        let executed = match config.test_remove.as_mut() {
                            Some(remove) => {
                                confirmed
                                    .execute_with_cancellable(
                                        &mut config.refresh,
                                        remove,
                                        &is_cancelled,
                                        wait_cancel,
                                    )
                                    .await
                            }
                            None => {
                                confirmed
                                    .execute_cancellable(
                                        &config.engine,
                                        &mut config.refresh,
                                        &is_cancelled,
                                        wait_cancel,
                                    )
                                    .await
                            }
                        };
                        #[cfg(not(test))]
                        let executed = confirmed
                            .execute_cancellable(
                                &config.engine,
                                &mut config.refresh,
                                &is_cancelled,
                                wait_cancel,
                            )
                            .await;
                        match executed {
                            Ok(value) => {
                                let close_error =
                                    close_session(&config.client, &config.session).await;
                                session_open = close_error.is_some();
                                let reply = MixedWorkerReply::Results {
                                    review_id: id,
                                    request_id,
                                    execution_error: value.filesystem.execution_error.clone(),
                                    refresh_error: value.filesystem.refresh_error.clone(),
                                    docker_error: value.docker_error.clone(),
                                    close_error,
                                };
                                results = Some(value);
                                cursor = None;
                                let _ = replies.send(reply);
                            }
                            Err(_) if *cancelled.borrow() => break,
                            Err(error) => {
                                let _ = replies.send(MixedWorkerReply::Failed {
                                    request: Some(request),
                                    error: error.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            IndexedReviewEvent::Wait | IndexedReviewEvent::Redraw => {}
            _ => {
                let _ = replies.send(MixedWorkerReply::Failed {
                    request: Some(request),
                    error: "unexpected mixed review request".into(),
                });
            }
        }
    }
    if session_open {
        close(&config.client, &config.session, &replies).await;
    } else {
        let _ = replies.send(MixedWorkerReply::Closed { error: None });
    }
}

async fn close(
    client: &Client,
    session: &SelectionSession,
    replies: &mpsc::Sender<MixedWorkerReply>,
) {
    let error = close_session(client, session).await;
    let _ = replies.send(MixedWorkerReply::Closed { error });
}

async fn close_session(client: &Client, session: &SelectionSession) -> Option<String> {
    match tokio::time::timeout(Duration::from_secs(5), client.selection_close(session)).await {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => Some("selection close was not confirmed".into()),
        Ok(Err(error)) => Some(error.to_string()),
        Err(_) => Some("selection close timed out".into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_page(
    plan: Option<&MixedIndexedReview>,
    results: Option<&MixedIndexedResults>,
    reason: &dyn Fn(&InventoryEntry) -> String,
    reason_store: Option<&IndexedMarks>,
    revision: Revision,
    review_id: u64,
    request_id: u64,
    kind: IndexedPageKind,
    direction: IndexedPageDirection,
    previous: Option<&Cursor>,
    sort: SortOrder,
) -> io::Result<(IndexedPage, Cursor)> {
    use IndexedPageDirection::{After, Before, First, Last};
    let previous = match direction {
        Before(id) => Some(
            previous
                .filter(|p| p.kind == kind && p.first == Some(id))
                .ok_or_else(|| io::Error::other("invalid preceding cursor"))?,
        ),
        After(id) => Some(
            previous
                .filter(|p| p.kind == kind && p.last == Some(id))
                .ok_or_else(|| io::Error::other("invalid following cursor"))?,
        ),
        First | Last => None,
        IndexedPageDirection::Sort(_) => return Err(io::Error::other("unresolved sort request")),
    };
    let reverse = matches!(direction, Last | Before(_));
    let boundary = match direction {
        Before(id) | After(id) => Some(id),
        First | Last => None,
        IndexedPageDirection::Sort(_) => return Err(io::Error::other("unresolved sort request")),
    };
    let mut rows: Vec<IndexedReviewRow> = Vec::new();
    let total = match kind {
        IndexedPageKind::Targets => {
            let evidence = plan
                .ok_or_else(|| io::Error::other("review is unavailable"))?
                .filesystem()
                .evidence();
            let anchor = boundary
                .map(|id| evidence.review_inventory_entry(id, reason_store))
                .transpose()?
                .flatten();
            if boundary.is_some() && anchor.is_none() {
                return Err(io::Error::other("invalid review cursor"));
            }
            let (items, total) = evidence.review_inventory_page(
                sort,
                reason_store,
                anchor.as_ref(),
                reverse,
                LIMIT,
            )?;
            for item in items {
                let mut reasons = Vec::new();
                if let Some(store) = reason_store {
                    for path in item
                        .item
                        .indexed
                        .entry
                        .path
                        .ancestors()
                        .take_while(|path| path.starts_with(store.root()))
                    {
                        for text in store.reasons(path)? {
                            if !reasons.contains(&text) {
                                reasons.push(text);
                            }
                        }
                    }
                }
                let detail = if reasons.is_empty() {
                    reason(&item.item)
                } else {
                    reasons.join("; ")
                };
                let allocation = item.allocated;
                rows.push(
                    IndexedReviewRow::review(
                        item,
                        (!detail.is_empty() && detail != "Marked selection").then_some(detail),
                    )
                    .with_allocation(allocation),
                );
            }
            total
        }
        IndexedPageKind::Members(owner) => {
            let evidence = plan
                .ok_or_else(|| io::Error::other("review is unavailable"))?
                .filesystem()
                .evidence();
            let items = if reverse {
                evidence.target_members_before(owner, boundary, LIMIT)?
            } else {
                evidence.target_members_page(owner, boundary, LIMIT)?
            };
            for item in items {
                let reasons = reason_store
                    .map(|store| store.reasons(&item.indexed.entry.path))
                    .transpose()?
                    .unwrap_or_default();
                let allocation = evidence.display_allocation(&item)?;
                rows.push(
                    IndexedReviewRow::member(
                        item,
                        (!reasons.is_empty()).then(|| reasons.join("; ")),
                    )
                    .with_allocation(allocation),
                );
            }
            evidence.target_member_count(owner)?
        }
        IndexedPageKind::Results => {
            let fs = &results
                .ok_or_else(|| io::Error::other("results are unavailable"))?
                .filesystem;
            let items = if reverse {
                fs.items_before(boundary, LIMIT)?
            } else {
                fs.items_page(boundary, LIMIT)?
            };
            for item in items {
                rows.push(IndexedReviewRow::result(item)?);
            }
            fs.target_count()?
        }
        IndexedPageKind::Names(owner) => {
            let fs = &results
                .ok_or_else(|| io::Error::other("results are unavailable"))?
                .filesystem;
            let items = if reverse {
                fs.names_before(owner, boundary, LIMIT)?
            } else {
                fs.names_page(owner, boundary, LIMIT)?
            };
            rows.extend(items.into_iter().map(IndexedReviewRow::name));
            fs.target_member_count(owner)?
        }
        IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults => {
            let total = if kind == IndexedPageKind::DockerTargets {
                plan.ok_or_else(|| io::Error::other("review is unavailable"))?
                    .docker()
                    .len()
            } else {
                results
                    .ok_or_else(|| io::Error::other("results are unavailable"))?
                    .docker_count()
            };
            let offset = match direction {
                First => 0,
                Last => total.saturating_sub(LIMIT as u64),
                Before(_) => previous.unwrap().offset.saturating_sub(LIMIT as u64),
                After(_) => previous.unwrap().offset + previous.unwrap().len,
                IndexedPageDirection::Sort(_) => {
                    return Err(io::Error::other("unresolved sort request"));
                }
            };
            let limit = if matches!(direction, Before(_)) {
                (previous.unwrap().offset - offset) as u32
            } else {
                LIMIT
            };
            if limit > 0 {
                if kind == IndexedPageKind::DockerTargets {
                    rows.extend(
                        plan.unwrap()
                            .docker()
                            .page(offset, limit)?
                            .into_iter()
                            .map(IndexedReviewRow::docker),
                    );
                } else {
                    rows.extend(
                        results
                            .unwrap()
                            .docker_page(offset, limit)?
                            .into_iter()
                            .map(IndexedReviewRow::docker_result),
                    );
                }
            }
            total
        }
    };
    if !matches!(
        kind,
        IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults
    ) {
        let root = reason_store
            .map(IndexedMarks::root)
            .or_else(|| plan.and_then(|plan| plan.filesystem().source_root()))
            .or_else(|| results.map(|results| results.filesystem.source_root()));
        if let Some(root) = root {
            for row in &mut rows {
                row.make_relative(root, None);
            }
        }
    }
    let len = rows.len() as u64;
    let offset = match direction {
        First => Some(0),
        Last => total.checked_sub(len),
        Before(_) => previous.unwrap().offset.checked_sub(len),
        After(_) => previous.unwrap().offset.checked_add(previous.unwrap().len),
        IndexedPageDirection::Sort(_) => return Err(io::Error::other("unresolved sort request")),
    }
    .ok_or_else(|| io::Error::other("invalid page offset"))?;
    let end = offset
        .checked_add(len)
        .filter(|end| *end <= total)
        .ok_or_else(|| io::Error::other("invalid page length"))?;
    let cursor = Cursor {
        kind,
        offset,
        first: rows.first().map(IndexedReviewRow::id),
        last: rows.last().map(IndexedReviewRow::id),
        len,
    };
    Ok((
        IndexedPage {
            review_id,
            request_id,
            revision,
            kind,
            offset,
            total,
            rows,
            has_previous: offset > 0,
            has_next: end < total,
        },
        cursor,
    ))
}

fn union_display_allocation(plan: &IndexedReviewUnion, item: &InventoryEntry) -> io::Result<Bytes> {
    let scope = plan
        .scopes()
        .iter()
        .find(|scope| {
            scope
                .source_root()
                .is_some_and(|root| item.indexed.entry.path.starts_with(root))
        })
        .ok_or_else(|| io::Error::other("indexed review source root is unavailable"))?;
    scope.evidence().display_allocation(item)
}

#[allow(clippy::too_many_arguments)]
fn make_union_page(
    plan: Option<&IndexedReviewUnion>,
    results: Option<&IndexedUnionResults>,
    reasons: &[IndexedMarks],
    revision: Revision,
    review_id: u64,
    request_id: u64,
    kind: IndexedPageKind,
    direction: IndexedPageDirection,
    previous: Option<&Cursor>,
    sort: SortOrder,
) -> io::Result<(IndexedPage, Cursor)> {
    use IndexedPageDirection::{After, Before, First, Last};
    let previous = match direction {
        Before(id) => Some(
            previous
                .filter(|p| p.kind == kind && p.first == Some(id))
                .ok_or_else(|| io::Error::other("invalid preceding cursor"))?,
        ),
        After(id) => Some(
            previous
                .filter(|p| p.kind == kind && p.last == Some(id))
                .ok_or_else(|| io::Error::other("invalid following cursor"))?,
        ),
        First | Last => None,
        IndexedPageDirection::Sort(_) => return Err(io::Error::other("unresolved sort request")),
    };
    let reverse = matches!(direction, Last | Before(_));
    let boundary = match direction {
        Before(id) | After(id) => Some(id),
        First | Last => None,
        IndexedPageDirection::Sort(_) => return Err(io::Error::other("unresolved sort request")),
    };
    let reason = |item: &InventoryEntry| -> io::Result<String> {
        let mut text = Vec::new();
        for store in reasons {
            for path in item
                .indexed
                .entry
                .path
                .ancestors()
                .take_while(|path| path.starts_with(store.root()))
            {
                for reason in store.reasons(path)? {
                    if !text.contains(&reason) {
                        text.push(reason);
                    }
                }
            }
        }
        Ok(if text.is_empty() {
            "Marked selection".into()
        } else {
            text.join("; ")
        })
    };
    let mut rows = Vec::new();
    let total = match kind {
        IndexedPageKind::Targets => {
            let plan = plan.ok_or_else(|| io::Error::other("review is unavailable"))?;
            let (items, total) =
                plan.review_inventory_page(reasons, sort, boundary, reverse, LIMIT)?;
            for item in items {
                let text = reason(&item.item)?;
                let allocation = item.allocated;
                rows.push(
                    IndexedReviewRow::review(
                        item,
                        (!text.is_empty() && text != "Marked selection").then_some(text),
                    )
                    .with_allocation(allocation),
                );
            }
            total
        }
        IndexedPageKind::Members(owner) => {
            let plan = plan.ok_or_else(|| io::Error::other("review is unavailable"))?;
            for item in plan.target_members_page(owner, boundary, LIMIT, reverse)? {
                let text = reason(&item)?;
                let allocation = union_display_allocation(plan, &item)?;
                rows.push(IndexedReviewRow::member(item, Some(text)).with_allocation(allocation));
            }
            plan.target_member_count(owner)?
        }
        IndexedPageKind::Results => {
            let results = results.ok_or_else(|| io::Error::other("results are unavailable"))?;
            for item in results.items_page(boundary, LIMIT, reverse)? {
                rows.push(IndexedReviewRow::result(item)?);
            }
            results.target_count()?
        }
        IndexedPageKind::Names(owner) => {
            let results = results.ok_or_else(|| io::Error::other("results are unavailable"))?;
            rows.extend(
                results
                    .names_page(owner, boundary, LIMIT, reverse)?
                    .into_iter()
                    .map(IndexedReviewRow::name),
            );
            results.target_member_count(owner)?
        }
        IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults => {
            let total = if kind == IndexedPageKind::DockerTargets {
                plan.ok_or_else(|| io::Error::other("review is unavailable"))?
                    .docker()
                    .len()
            } else {
                results
                    .ok_or_else(|| io::Error::other("results are unavailable"))?
                    .docker_count()
            };
            let offset = match direction {
                First => 0,
                Last => total.saturating_sub(LIMIT as u64),
                Before(_) => previous.unwrap().offset.saturating_sub(LIMIT as u64),
                After(_) => previous.unwrap().offset + previous.unwrap().len,
                IndexedPageDirection::Sort(_) => {
                    return Err(io::Error::other("unresolved sort request"));
                }
            };
            let limit = if matches!(direction, Before(_)) {
                (previous.unwrap().offset - offset) as u32
            } else {
                LIMIT
            };
            if limit > 0 {
                if kind == IndexedPageKind::DockerTargets {
                    rows.extend(
                        plan.unwrap()
                            .docker()
                            .page(offset, limit)?
                            .into_iter()
                            .map(IndexedReviewRow::docker),
                    );
                } else {
                    rows.extend(
                        results
                            .unwrap()
                            .docker_page(offset, limit)?
                            .into_iter()
                            .map(IndexedReviewRow::docker_result),
                    );
                }
            }
            total
        }
    };
    if !matches!(
        kind,
        IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults
    ) {
        let mut roots: Vec<&std::path::Path> = plan
            .map(|plan| {
                plan.scopes()
                    .iter()
                    .filter_map(|scope| scope.source_root())
                    .collect()
            })
            .or_else(|| {
                results.map(|results| {
                    results
                        .scopes
                        .iter()
                        .map(|scope| match scope {
                            crate::cleanup::IndexedUnionScopeResult::Untouched(item) => item.root(),
                            crate::cleanup::IndexedUnionScopeResult::Complete { root, .. } => {
                                root.as_path()
                            }
                        })
                        .collect()
                })
            })
            .unwrap_or_else(|| reasons.iter().map(IndexedMarks::root).collect());
        roots.sort();
        roots.dedup();
        let mut order: Vec<usize> = (0..roots.len()).collect();
        order.sort_by_key(|index| std::cmp::Reverse(roots[*index].components().count()));
        for row in &mut rows {
            for &index in &order {
                if row.make_relative(roots[index], (roots.len() > 1).then_some(index + 1)) {
                    break;
                }
            }
        }
    }
    let len = rows.len() as u64;
    let offset = match direction {
        First => Some(0),
        Last => total.checked_sub(len),
        Before(_) => previous.unwrap().offset.checked_sub(len),
        After(_) => previous.unwrap().offset.checked_add(previous.unwrap().len),
        IndexedPageDirection::Sort(_) => return Err(io::Error::other("unresolved sort request")),
    }
    .ok_or_else(|| io::Error::other("invalid page offset"))?;
    let end = offset
        .checked_add(len)
        .filter(|end| *end <= total)
        .ok_or_else(|| io::Error::other("invalid page length"))?;
    let cursor = Cursor {
        kind,
        offset,
        first: rows.first().map(IndexedReviewRow::id),
        last: rows.last().map(IndexedReviewRow::id),
        len,
    };
    Ok((
        IndexedPage {
            review_id,
            request_id,
            revision,
            kind,
            offset,
            total,
            rows,
            has_previous: offset > 0,
            has_next: end < total,
        },
        cursor,
    ))
}

async fn close_union_sessions(
    client: &Client,
    sessions: &mut Vec<SelectionSession>,
) -> Option<String> {
    let mut errors = Vec::new();
    for session in sessions.drain(..) {
        if let Some(error) = close_session(client, &session).await {
            errors.push(error);
        }
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

async fn run_union(
    config: UnstagedUnionWorkerConfig,
    requests: mpsc::Receiver<IndexedReviewEvent>,
    replies: mpsc::Sender<MixedWorkerReply>,
    mut cancelled: watch::Receiver<bool>,
    #[cfg(test)] phase: std::sync::Arc<std::sync::atomic::AtomicU8>,
) {
    let UnstagedUnionWorkerConfig {
        directory,
        client,
        scopes,
        authorized_local_roots,
        docker,
        expected_docker,
        engine,
        mut refresh,
        #[cfg(test)]
        mut test_remove,
        #[cfg(test)]
        test_sessions,
        #[cfg(test)]
        test_stage_probe,
        #[cfg(test)]
        test_execution_probe,
    } = config;
    if !authorized_local_roots.is_empty() && !client.local_endpoint() {
        let _ = replies.send(MixedWorkerReply::Failed {
            request: None,
            error: "local cleanup requires a local indexed endpoint".into(),
        });
        return;
    }
    let local = !scopes.is_empty()
        && scopes.iter().all(|scope| {
            authorized_local_roots
                .iter()
                .any(|root| root.matches_indexed(&scope.root))
        });
    #[cfg(test)]
    phase.store(1, std::sync::atomic::Ordering::Relaxed);
    let normalized =
        match normalize_indexed_scopes(&directory, &client, scopes, &mut cancelled).await {
            Ok(scopes) => scopes,
            Err(error) => {
                let reply = if *cancelled.borrow() {
                    MixedWorkerReply::Closed { error: None }
                } else {
                    MixedWorkerReply::Failed {
                        request: None,
                        error: error.to_string(),
                    }
                };
                let _ = replies.send(reply);
                return;
            }
        };
    #[cfg(test)]
    phase.store(2, std::sync::atomic::Ordering::Relaxed);
    let docker = match docker {
        MixedDockerInput::Frozen(docker)
            if docker.is_frozen() && docker.len() == expected_docker =>
        {
            Ok(docker)
        }
        MixedDockerInput::Frozen(_) => Err("Docker selection is incomplete".to_owned()),
        MixedDockerInput::Owned(objects) => (|| {
            #[cfg(test)]
            phase.store(8, std::sync::atomic::Ordering::Relaxed);
            let mut frozen = IndexedDockerMarks::new(&directory).map_err(|e| e.to_string())?;
            for batch in objects.chunks(128) {
                if *cancelled.borrow() {
                    return Err("cancelled".into());
                }
                #[cfg(test)]
                phase.store(9, std::sync::atomic::Ordering::Relaxed);
                frozen.append(batch).map_err(|e| e.to_string())?;
            }
            #[cfg(test)]
            phase.store(10, std::sync::atomic::Ordering::Relaxed);
            frozen.freeze(expected_docker).map_err(|e| e.to_string())?;
            Ok(frozen)
        })(),
    };
    let docker = match docker {
        Ok(docker) => docker,
        Err(error) => {
            let reply = if *cancelled.borrow() {
                MixedWorkerReply::Closed { error: None }
            } else {
                MixedWorkerReply::Failed {
                    request: None,
                    error,
                }
            };
            let _ = replies.send(reply);
            return;
        }
    };
    let mut sessions = Vec::new();
    let mut reasons = Vec::new();
    let mut scopes = Vec::new();
    for scope in normalized {
        let local_root = if local {
            authorized_local_roots
                .iter()
                .find(|root| root.matches_indexed(&scope.root))
                .cloned()
        } else {
            None
        };
        let (dummy, stage_replies) = mpsc::channel();
        #[cfg(test)]
        phase.store(3, std::sync::atomic::Ordering::Relaxed);
        let staged = stage(
            UnstagedMixedWorkerConfig {
                directory: directory.clone(),
                client: client.clone(),
                marks: scope.marks,
                root_identity: scope.root.object,
                local_root,
                docker: MixedDockerInput::Owned(Vec::new()),
                expected_docker: 0,
                engine: engine.clone(),
                refresh: Box::new(|_| Ok(())),
                reason: Box::new(|_| "Marked selection".into()),
                #[cfg(test)]
                test_remove: None,
                #[cfg(test)]
                test_probe: None,
            },
            &dummy,
            &mut cancelled,
        )
        .await;
        let (staged, marks) = match staged {
            Ok(Some(staged)) => staged,
            other => {
                let mut errors = Vec::new();
                if let Some(error) = close_union_sessions(&client, &mut sessions).await {
                    errors.push(error);
                }
                if let Err(error) = other {
                    errors.push(error);
                }
                for reply in stage_replies.try_iter() {
                    match reply {
                        MixedWorkerReply::Failed { error, .. }
                        | MixedWorkerReply::Closed { error: Some(error) } => errors.push(error),
                        _ => {}
                    }
                }
                let error = (!errors.is_empty()).then(|| errors.join("; "));
                let reply = if *cancelled.borrow() {
                    MixedWorkerReply::Closed { error }
                } else {
                    MixedWorkerReply::Failed {
                        request: None,
                        error: error.unwrap_or_else(|| "staging failed".into()),
                    }
                };
                let _ = replies.send(reply);
                return;
            }
        };
        sessions.push(staged.session.clone());
        #[cfg(test)]
        if let Some(recorded) = &test_sessions {
            recorded.lock().unwrap().push(staged.session.clone());
        }
        #[cfg(test)]
        if let Some(probe) = &test_stage_probe {
            probe();
        }
        #[cfg(test)]
        phase.store(4, std::sync::atomic::Ordering::Relaxed);
        let evidence = if *cancelled.borrow() {
            None
        } else {
            tokio::select! {
                biased;
                _ = cancelled.changed() => None,
                result = IndexedEvidence::from_session_with_source_measurements(&directory, &client, &staged.session, &staged.summary, staged.local_root.is_none(), || { let _ = replies.send(MixedWorkerReply::Scanning); }) => Some(result),
            }
        };
        let evidence = match evidence {
            Some(Ok(evidence)) => evidence,
            other => {
                let close_error = close_union_sessions(&client, &mut sessions).await;
                let reply = match other {
                    Some(Err(error)) => MixedWorkerReply::Failed {
                        request: None,
                        error: format!("{error}; close: {close_error:?}"),
                    },
                    _ => MixedWorkerReply::Closed { error: close_error },
                };
                let _ = replies.send(reply);
                return;
            }
        };
        match IndexedReview::new(
            evidence,
            staged.summary.watermark,
            staged.local_root.as_ref(),
        ) {
            Ok(scope) => scopes.push(scope),
            Err(error) => {
                let close_error = close_union_sessions(&client, &mut sessions).await;
                let _ = replies.send(MixedWorkerReply::Failed {
                    request: None,
                    error: format!("{error}; close: {close_error:?}"),
                });
                return;
            }
        }
        reasons.push(marks);
    }
    let mut plan = match IndexedReviewUnion::new(scopes, docker) {
        Ok(plan) => Some(plan),
        Err(error) => {
            let close_error = close_union_sessions(&client, &mut sessions).await;
            let _ = replies.send(MixedWorkerReply::Failed {
                request: None,
                error: format!("{error}; close: {close_error:?}"),
            });
            return;
        }
    };
    let check = cancelled.clone();
    let is_cancelled = || *check.borrow();
    if plan.as_ref().is_some_and(|plan| {
        plan.scopes().iter().any(|scope| {
            scope.is_locally_verified()
                && scope.evidence().has_missing_allocations().unwrap_or(false)
        })
    }) {
        let _ = replies.send(MixedWorkerReply::Scanning);
    }
    #[cfg(test)]
    phase.store(5, std::sync::atomic::Ordering::Relaxed);
    let estimate = plan
        .as_mut()
        .unwrap()
        .reclaim_estimate_parallel(&is_cancelled)
        .unwrap_or(Bytes::Unknown);
    if *cancelled.borrow() {
        let error = close_union_sessions(&client, &mut sessions).await;
        let _ = replies.send(MixedWorkerReply::Closed { error });
        return;
    }
    let widget = match IndexedCleanupReview::from_union(plan.as_ref().unwrap(), estimate) {
        Ok(widget) => widget,
        Err(error) => {
            let close_error = close_union_sessions(&client, &mut sessions).await;
            let _ = replies.send(MixedWorkerReply::Failed {
                request: None,
                error: format!("{error}; close: {close_error:?}"),
            });
            return;
        }
    };
    let revision = plan.as_ref().unwrap().revision();
    let review_id = widget.review_id();
    #[cfg(test)]
    phase.store(6, std::sync::atomic::Ordering::Relaxed);
    if replies
        .send(MixedWorkerReply::Ready(Box::new(widget)))
        .is_err()
    {
        close_union_sessions(&client, &mut sessions).await;
        return;
    }
    let mut results: Option<IndexedUnionResults> = None;
    let mut cursor = None;
    let mut review_sort = SortOrder::SelectedFirst;
    let mut last_request = None;
    while let Ok(request) = requests.recv() {
        if *cancelled.borrow() && results.is_none() {
            break;
        }
        let identity = match request {
            IndexedReviewEvent::Page {
                review_id,
                request_id,
                ..
            }
            | IndexedReviewEvent::Mode {
                review_id,
                request_id,
                ..
            }
            | IndexedReviewEvent::Confirm {
                review_id,
                request_id,
                ..
            } => Some((review_id, request_id)),
            _ => None,
        };
        if let Some((id, sequence)) = identity {
            if id != review_id || last_request.is_some_and(|old| sequence <= old) {
                let _ = replies.send(MixedWorkerReply::Failed {
                    request: Some(request),
                    error: "stale mixed review request".into(),
                });
                continue;
            }
            last_request = Some(sequence);
        }
        match request {
            IndexedReviewEvent::Close => break,
            IndexedReviewEvent::Page {
                review_id: id,
                request_id,
                kind,
                direction,
            } if id == review_id => {
                let direction = if let IndexedPageDirection::Sort(order) = direction {
                    review_sort = order;
                    IndexedPageDirection::First
                } else {
                    direction
                };
                match make_union_page(
                    plan.as_ref(),
                    results.as_ref(),
                    &reasons,
                    revision,
                    id,
                    request_id,
                    kind,
                    direction,
                    cursor.as_ref(),
                    review_sort,
                ) {
                    Ok((page, next)) => {
                        cursor = Some(next);
                        if replies.send(MixedWorkerReply::Page(page)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = replies.send(MixedWorkerReply::Failed {
                            request: Some(request),
                            error: error.to_string(),
                        });
                    }
                }
            }
            IndexedReviewEvent::Mode {
                review_id: id,
                request_id,
                mode,
            } if id == review_id && plan.is_some() => {
                let changed = plan.take().unwrap().with_mode(mode);
                // Mode changes do not change the selected objects or their sizes.
                if *cancelled.borrow() {
                    break;
                }
                plan = Some(changed);
                let _ = replies.send(MixedWorkerReply::Mode {
                    review_id: id,
                    request_id,
                    mode,
                    estimate,
                });
            }
            IndexedReviewEvent::Confirm {
                review_id: id,
                request_id,
                mode,
            } if id == review_id && plan.as_ref().is_some_and(|p| p.mode() == mode) => {
                let current = plan.take().unwrap();
                match current.confirm_cancellable(mode.confirmation(), &is_cancelled) {
                    Err(_) if *cancelled.borrow() => break,
                    Err(rejected) => {
                        plan = Some(*rejected);
                        let _ = replies.send(MixedWorkerReply::Failed {
                            request: Some(request),
                            error: "combined review failed revalidation".into(),
                        });
                    }
                    Ok(confirmed) => {
                        #[cfg(test)]
                        let executed = {
                            if let Some(probe) = &test_execution_probe {
                                probe(None);
                            }
                            let result = confirmed
                                .execute_with_cancellable(
                                    &mut refresh,
                                    |object| match test_remove.as_mut() {
                                        Some(remove) => remove(object),
                                        None => engine.remove_for_cleanup(object),
                                    },
                                    &is_cancelled,
                                    &mut cancelled,
                                    |scope| {
                                        if let Some(probe) = &test_execution_probe {
                                            probe(Some(scope));
                                        }
                                    },
                                )
                                .await;
                            if let Some(probe) = &test_execution_probe {
                                probe(Some(usize::MAX));
                            }
                            result
                        };
                        #[cfg(not(test))]
                        let executed = confirmed
                            .execute_cancellable(
                                &engine,
                                &mut refresh,
                                &is_cancelled,
                                &mut cancelled,
                            )
                            .await;
                        match executed {
                            Ok(value) => {
                                let mut execution = Vec::new();
                                let mut refresh_errors = Vec::new();
                                for scope in &value.scopes {
                                    if let crate::cleanup::IndexedUnionScopeResult::Complete {
                                        result,
                                        ..
                                    } = scope
                                    {
                                        if let Some(error) = &result.execution_error {
                                            execution.push(error.clone());
                                        }
                                        if let Some(error) = &result.refresh_error {
                                            refresh_errors.push(error.clone());
                                        }
                                    }
                                }
                                let close_error =
                                    close_union_sessions(&client, &mut sessions).await;
                                let reply = MixedWorkerReply::Results {
                                    review_id: id,
                                    request_id,
                                    execution_error: (!execution.is_empty())
                                        .then(|| execution.join("; ")),
                                    refresh_error: (!refresh_errors.is_empty())
                                        .then(|| refresh_errors.join("; ")),
                                    docker_error: value.docker_error.clone(),
                                    close_error,
                                };
                                results = Some(value);
                                cursor = None;
                                let _ = replies.send(reply);
                            }
                            Err(_) if *cancelled.borrow() => break,
                            Err(error) => {
                                let _ = replies.send(MixedWorkerReply::Failed {
                                    request: Some(request),
                                    error: error.to_string(),
                                });
                                break;
                            }
                        }
                    }
                }
            }
            IndexedReviewEvent::Wait | IndexedReviewEvent::Redraw => {}
            _ => {
                let _ = replies.send(MixedWorkerReply::Failed {
                    request: Some(request),
                    error: "invalid combined review request".into(),
                });
            }
        }
    }
    let error = close_union_sessions(&client, &mut sessions).await;
    let _ = replies.send(MixedWorkerReply::Closed { error });
}

async fn stage(
    config: UnstagedMixedWorkerConfig,
    replies: &mpsc::Sender<MixedWorkerReply>,
    cancelled: &mut watch::Receiver<bool>,
) -> Result<Option<(MixedWorkerConfig, IndexedMarks)>, String> {
    let UnstagedMixedWorkerConfig {
        directory,
        client,
        marks,
        root_identity,
        local_root,
        docker,
        expected_docker,
        engine,
        refresh,
        reason,
        #[cfg(test)]
        test_remove,
        #[cfg(test)]
        test_probe,
    } = config;
    let frozen = match docker {
        MixedDockerInput::Frozen(frozen)
            if frozen.is_frozen() && frozen.len() == expected_docker =>
        {
            frozen
        }
        MixedDockerInput::Frozen(_) => return Err("Docker selection is incomplete".into()),
        MixedDockerInput::Owned(docker) => {
            let mut frozen = IndexedDockerMarks::new(&directory).map_err(|e| e.to_string())?;
            for batch in docker.chunks(128) {
                if *cancelled.borrow() {
                    let _ = replies.send(MixedWorkerReply::Closed { error: None });
                    return Ok(None);
                }
                frozen.append(batch).map_err(|e| e.to_string())?;
            }
            frozen.freeze(expected_docker).map_err(|e| e.to_string())?;
            frozen
        }
    };
    if *cancelled.borrow() {
        let _ = replies.send(MixedWorkerReply::Closed { error: None });
        return Ok(None);
    }
    let root = marks.root().to_owned();
    let revision = marks.watermark();
    let count = marks.len();
    if count == 0 {
        return Err("filesystem selection is empty".into());
    }
    // Once the start request is sent, wait briefly for the session ID even if
    // cancellation arrives, so that a successfully created stage can be closed.
    let session = tokio::time::timeout(
        Duration::from_secs(5),
        client.selection_start(&SelectionStart {
            root,
            root_identity,
            watermark: revision,
        }),
    )
    .await
    .map_err(|_| "selection start timed out; remote stage ownership is unknown".to_owned())?
    .map_err(|error| crate::tui::selection_union::selection_start_failure(&error, false))?;
    let staged: Result<SelectionResult, String> = async {
        let mut offset = 0;
        while offset < count {
            if *cancelled.borrow() {
                return Err("cancelled".into());
            }
            let batch = marks.page(offset, 512).map_err(|e| e.to_string())?;
            if batch.is_empty() {
                return Err("selection mark page ended early".into());
            }
            let expected = offset
                .checked_add(batch.len() as u64)
                .ok_or("selection count overflow")?;
            let request = SelectionAppend {
                session: session.session.clone(),
                offset,
                marks: batch,
            };
            let reply = tokio::select! {
                _ = cancelled.changed() => return Err("cancelled".into()),
                reply = client.selection_append(&request) => reply.map_err(|e| e.to_string())?,
            };
            if reply.next != expected || expected > count {
                return Err("selection append offset changed".into());
            }
            offset = expected;
        }
        let mut offset = 0;
        loop {
            if *cancelled.borrow() {
                return Err("cancelled".into());
            }
            let request = SelectionPageRequest {
                session: session.session.clone(),
                offset,
                limit: 512,
            };
            let page = tokio::select! {
                _ = cancelled.changed() => return Err("cancelled".into()),
                page = client.selection_finish_page(&request) => page.map_err(|e| e.to_string())?,
            };
            if page.watermark != revision {
                return Err("selection revision changed".into());
            }
            match (page.next, page.result) {
                (Some(next), None) if next > offset && next <= count => offset = next,
                (None, Some(summary))
                    if summary.watermark == revision && summary.marks == count =>
                {
                    return Ok(summary);
                }
                _ => return Err("selection finish returned inconsistent progress".into()),
            }
        }
    }
    .await;
    match staged {
        Ok(summary) if !*cancelled.borrow() => Ok(Some((
            MixedWorkerConfig {
                directory,
                client,
                session,
                summary,
                local_root,
                docker: frozen,
                engine,
                refresh,
                reason,
                #[cfg(test)]
                test_remove,
                #[cfg(test)]
                test_probe,
            },
            marks,
        ))),
        result => {
            if let Err(error) = result
                && error != "cancelled"
            {
                let _ = replies.send(MixedWorkerReply::Failed {
                    request: None,
                    error,
                });
            }
            close(&client, &session, replies).await;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{Api, ListenerConfig, Refresh, RefreshReply, SelectionAppend, SelectionStart},
        docker::DockerObject,
        index::{Index, selection::SelectionMark},
        tui::input::Input,
    };
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use std::{fs, ops::ControlFlow, sync::Arc};

    struct FixtureRefresh(PathBuf);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }
    async fn next(worker: &MixedReviewWorker) -> MixedWorkerReply {
        next_phase(worker, "worker test").await
    }

    async fn next_phase(worker: &MixedReviewWorker, phase: &str) -> MixedWorkerReply {
        next_with_progress(worker, phase, &|| 0, &|| String::new()).await
    }

    async fn next_with_progress(
        worker: &MixedReviewWorker,
        phase: &str,
        progress: &impl Fn() -> usize,
        diagnostic: &impl Fn() -> String,
    ) -> MixedWorkerReply {
        let mut observed = progress();
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(reply) = worker.try_reply().unwrap() {
                if matches!(reply, MixedWorkerReply::Scanning) {
                    continue;
                }
                return reply;
            }
            let current = progress();
            if current != observed {
                observed = current;
                deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "worker reply timed out at {phase}; worker phase: {}; progress {observed}; {}",
                worker.test_phase(),
                diagnostic()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_revision_gap_before_mutation_cancels_confirmed_union() {
        exercise_gap(false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gap_after_first_root_keeps_results_pageable() {
        exercise_gap(true, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_receipt_blocks_confirmed_union_before_first_mutation() {
        exercise_gap(false, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_receipt_after_first_root_preserves_results_and_stops_rest() {
        exercise_gap(true, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn websocket_revision_stops_confirmed_union_before_first_mutation() {
        exercise_gap(false, 2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn websocket_revision_after_first_root_preserves_results() {
        exercise_gap(true, 2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_root_gap_after_mutation_keeps_result_and_stops_docker() {
        use crate::tui::cleanup_review::IndexedReviewHost;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let file = root.join("file");
        fs::write(&file, b"disposable").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &file).unwrap().unwrap().entry;
        let revision = read.watermark();
        let mut marks = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        marks
            .append(
                &root,
                revision,
                &[SelectionMark {
                    path: entry.path,
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                }],
            )
            .unwrap();
        drop(read);
        let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let entered_refresh = entered.clone();
        let barrier_refresh = barrier.clone();
        let docker_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let docker_capture = docker_calls.clone();
        let worker = MixedReviewWorker::start_from_marks(UnstagedMixedWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            marks,
            root_identity: root_entry.object,
            local_root: Some(NativeCleanupRoot::capture(&root).unwrap()),
            docker: MixedDockerInput::Owned(vec![DockerObject::dangling_test_image("single-gap")]),
            expected_docker: 1,
            engine: DockerEngine::default(),
            refresh: Box::new(move |_| {
                entered_refresh.notify_one();
                barrier_refresh.wait();
                Ok(())
            }),
            reason: Box::new(|_| "selected".into()),
            test_remove: Some(Box::new(move |_| {
                docker_capture.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::cleanup::CleanupOutcome::Removed
            })),
            test_probe: None,
        })
        .unwrap();
        let mut host = IndexedReviewHost::with_initial_mode(worker, Some(CleanupMode::Permanent));
        let mut input = Input::new(false);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                host.poll();
                if host
                    .terminal_test_state()
                    .is_some_and(|state| state.0 && state.1 == CleanupMode::Permanent && !state.2)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        for event in [
            key(KeyCode::Enter),
            key(KeyCode::Char('y')),
            key(KeyCode::Enter),
            Event::Paste("DELETE PERMANENTLY".into()),
            key(KeyCode::Enter),
        ] {
            host.event(&mut input, &event);
        }
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        assert!(!file.exists());
        assert!(host.invalidate_scope(&mut input));
        barrier.wait();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                host.poll();
                if host.context() == crate::tui::input::Context::IndexedCleanupResults
                    && host.terminal_test_state().is_some_and(|state| state.0)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("single-root result page remains available");
        let area = ratatui::layout::Rect::new(0, 0, 120, 25);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        host.draw(
            area,
            &mut buffer,
            ratatui::style::Style::default(),
            crate::map::Glyphs::Ascii,
        );
        let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("Removed"));
        assert_eq!(docker_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        host.event(&mut input, &key(KeyCode::Esc));
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                host.poll();
                if host.terminal_test_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }

    async fn exercise_gap(after_first_root: bool, stream_mode: u8) {
        use crate::tui::cleanup_review::{IndexedReviewHost, IndexedReviewHostEvent};
        struct Roots(Vec<PathBuf>);
        impl Refresh for Roots {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| {
                let root = temp.path().join(name);
                fs::create_dir(&root).unwrap();
                fs::write(root.join("file"), b"disposable").unwrap();
                fs::canonicalize(root).unwrap()
            })
            .collect();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let mut scopes = Vec::new();
        for root in &roots {
            let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
            let entry = read
                .by_path(root, &root.join("file"))
                .unwrap()
                .unwrap()
                .entry;
            let mut marks = IndexedMarks::new(temp.path(), root, revision).unwrap();
            marks
                .append(
                    root,
                    revision,
                    &[SelectionMark {
                        path: entry.path,
                        object: entry.object,
                        kind: entry.kind,
                        created: entry.created_at,
                    }],
                )
                .unwrap();
            scopes.push(IndexedScopeMarks {
                root: root_entry,
                marks,
            });
        }
        drop(read);
        let api = Api::new(index.clone(), Arc::new(Roots(roots.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let mut live_feed = if stream_mode == 2 {
            let request = crate::api::DirectoryRequest {
                root: roots[0].clone(),
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            };
            let mut feed = crate::tui::paged_live::PagedFeed::start(
                client.clone(),
                request,
                Duration::from_millis(16),
            )
            .unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(frame) = feed.view.borrow_and_update().frame.clone() {
                        break frame;
                    }
                    feed.view.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            assert_eq!(frame.page.watermark, revision);
            let root_entry = frame.snapshot.root().clone();
            assert!(feed.update_interest(
                roots[0].clone(),
                revision,
                frame.request.clone(),
                vec![root_entry],
                0,
                false
            ));
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    feed.poll_stage();
                    let view = feed.view.borrow().clone();
                    if view.connected
                        && !view.refreshing
                        && view.observed == Some(revision)
                        && feed.interest_ready(&view)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            Some(feed)
        } else {
            None
        };
        let entered = Arc::new(tokio::sync::Notify::new());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let entered_probe = entered.clone();
        let barrier_probe = barrier.clone();
        let refreshes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let refresh_capture = refreshes.clone();
        let docker_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let docker_capture = docker_calls.clone();
        let sessions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            scopes,
            authorized_local_roots: roots
                .iter()
                .map(|root| NativeCleanupRoot::capture(root).unwrap())
                .collect(),
            docker: MixedDockerInput::Owned(vec![DockerObject::dangling_test_image("gap-fixture")]),
            expected_docker: 1,
            engine: DockerEngine::default(),
            refresh: Box::new(move |root| {
                refresh_capture.lock().unwrap().push(root.to_owned());
                Ok(())
            }),
            test_remove: Some(Box::new(move |_| {
                docker_capture.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::cleanup::CleanupOutcome::Removed
            })),
            test_sessions: Some(sessions.clone()),
            test_stage_probe: None,
            test_execution_probe: Some(Arc::new(move |scope| {
                if (!after_first_root && scope.is_none()) || (after_first_root && scope == Some(1))
                {
                    entered_probe.notify_one();
                    barrier_probe.wait();
                }
            })),
        })
        .unwrap();
        let proof_signal = worker.proof_invalidator();
        let gate = live_feed.as_ref().map_or_else(
            || Arc::new(crate::tui::paged_proof::PagedProofGate::default()),
            |feed| Arc::clone(&feed.proof_gate),
        );
        let (view_tx, synthetic_view) =
            tokio::sync::watch::channel(crate::tui::paged_live::PagedView {
                connected: true,
                ..Default::default()
            });
        let view_rx = live_feed
            .as_ref()
            .map_or_else(|| synthetic_view.clone(), |feed| feed.view.clone());
        let signalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_at_signal = Arc::new(std::sync::Mutex::new(None));
        if stream_mode != 0 {
            assert!(gate.arm(
                &view_rx,
                Arc::new(move |view| view.connected
                    && (stream_mode != 2 || view.observed == Some(revision)))
            ));
            let signalled = signalled.clone();
            let signal_view = view_rx.clone();
            let observed_at_signal = observed_at_signal.clone();
            gate.attach(Arc::new(move || {
                *observed_at_signal.lock().unwrap() = signal_view.borrow().observed;
                proof_signal.invalidate();
                signalled.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        let mut host = IndexedReviewHost::with_initial_mode(worker, Some(CleanupMode::Permanent));
        let mut input = Input::new(false);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                host.poll();
                if host
                    .terminal_test_state()
                    .is_some_and(|state| state.0 && state.1 == CleanupMode::Permanent && !state.2)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        for event in [
            key(KeyCode::Enter),
            key(KeyCode::Char('y')),
            key(KeyCode::Enter),
            Event::Paste("DELETE PERMANENTLY".into()),
            key(KeyCode::Enter),
        ] {
            host.event(&mut input, &event);
        }
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        if stream_mode != 0 {
            if stream_mode == 1 {
                crate::tui::paged_live::fence_received_event(
                    &gate,
                    &Ok(crate::api::StreamEvent::CommitPaged {
                        revision: crate::index::Revision(revision.0 + 1),
                    }),
                );
            } else {
                fs::write(roots[1].join("external-change"), b"new").unwrap();
                let scan = index
                    .scan(&roots[1], |_| ControlFlow::Continue(()))
                    .unwrap();
                let commit = index.commit(&[scan]).unwrap().unwrap();
                api.publish(&[commit]).unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !signalled.load(std::sync::atomic::Ordering::SeqCst) {
                        if let Some(feed) = &mut live_feed {
                            feed.poll_stage();
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("websocket receipt must invalidate the proof");
                assert_eq!(*observed_at_signal.lock().unwrap(), Some(revision));
            }
            assert!(signalled.load(std::sync::atomic::Ordering::SeqCst));
            // The worker must stop solely from feed receipt, before UI invalidation.
            barrier.wait();
        } else {
            assert!(host.invalidate_scope(&mut input));
            barrier.wait();
        }
        drop(view_tx);
        if after_first_root {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    host.poll();
                    if host.terminal_test_results_ready() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("started results remain pageable");
            assert!(!roots[0].join("file").exists());
            assert!(roots[1].join("file").exists());
            assert_eq!(*refreshes.lock().unwrap(), vec![roots[0].clone()]);
            assert_eq!(
                host.event(&mut input, &key(KeyCode::Esc)),
                IndexedReviewHostEvent::Redraw
            );
        } else {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    host.poll();
                    if host.terminal_test_closed() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("invalidated preflight closes");
            assert!(roots.iter().all(|root| root.join("file").exists()));
            assert!(refreshes.lock().unwrap().is_empty());
        }
        assert_eq!(docker_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                host.poll();
                if host.terminal_test_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let recorded = sessions.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        for session in recorded {
            assert!(client.selection_close(&session).await.is_err());
        }
        drop(live_feed);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn union_worker_reviews_confirms_executes_and_closes_all_sessions() {
        struct Roots(Vec<PathBuf>);
        impl Refresh for Roots {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| {
                let root = temp.path().join(name);
                fs::create_dir(&root).unwrap();
                fs::write(root.join("file"), b"disposable").unwrap();
                fs::canonicalize(root).unwrap()
            })
            .collect();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let mut scope_sets = Vec::new();
        for _ in 0..4 {
            let mut scopes = Vec::new();
            for (root_index, root) in roots.iter().enumerate() {
                let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
                let entry = read
                    .by_path(root, &root.join("file"))
                    .unwrap()
                    .unwrap()
                    .entry;
                let mut marks = IndexedMarks::new(temp.path(), root, revision).unwrap();
                marks
                    .append(
                        root,
                        revision,
                        &[SelectionMark {
                            path: entry.path,
                            object: entry.object,
                            kind: entry.kind,
                            created: entry.created_at,
                        }],
                    )
                    .unwrap();
                marks
                    .set_review_order(&root.join("file"), 1 - root_index)
                    .unwrap();
                scopes.push(IndexedScopeMarks {
                    root: root_entry,
                    marks,
                });
            }
            scope_sets.push(scopes);
        }
        let scopes = scope_sets.remove(0);
        let cancel_scopes = scope_sets.remove(0);
        let failure_scopes = scope_sets.remove(0);
        let denied_scopes = scope_sets.remove(0);
        drop(read);
        let index_handle = index.clone();
        let api = Api::new(index, Arc::new(Roots(roots.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let cancelled_sessions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let entered_probe = entered.clone();
        let barrier_probe = barrier.clone();
        let cancelled_worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            scopes: cancel_scopes,
            authorized_local_roots: roots
                .iter()
                .map(|root| NativeCleanupRoot::capture(root).unwrap())
                .collect(),
            docker: MixedDockerInput::Owned(Vec::new()),
            expected_docker: 0,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| panic!("cancelled staging must not refresh")),
            test_remove: None,
            test_sessions: Some(cancelled_sessions.clone()),
            test_stage_probe: Some(Arc::new(move || {
                entered_probe.notify_one();
                barrier_probe.wait();
            })),
            test_execution_probe: None,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        cancelled_worker.cancel();
        barrier.wait();
        assert!(matches!(
            next(&cancelled_worker).await,
            MixedWorkerReply::Closed { error: None }
        ));
        let recorded_cancel = cancelled_sessions.lock().unwrap().clone();
        assert_eq!(recorded_cancel.len(), 1);
        assert!(client.selection_close(&recorded_cancel[0]).await.is_err());
        assert!(roots.iter().all(|root| root.join("file").exists()));
        let denied_sessions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let denied_worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            scopes: denied_scopes,
            authorized_local_roots: vec![NativeCleanupRoot::capture(&roots[0]).unwrap()],
            docker: MixedDockerInput::Owned(Vec::new()),
            expected_docker: 0,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| panic!("untrusted review must not refresh")),
            test_remove: None,
            test_sessions: Some(denied_sessions.clone()),
            test_stage_probe: None,
            test_execution_probe: None,
        })
        .unwrap();
        let denied_widget = match next(&denied_worker).await {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected read-only review"),
        };
        assert!(
            denied_widget.terminal_test_state().2,
            "an unproven second root must block execution"
        );
        let denied_id = denied_widget.review_id();
        denied_worker
            .submit(denied_widget.initial_request())
            .unwrap();
        assert!(matches!(
            next(&denied_worker).await,
            MixedWorkerReply::Page(_)
        ));
        denied_worker
            .submit(IndexedReviewEvent::Confirm {
                review_id: denied_id,
                request_id: 1,
                mode: CleanupMode::Trash,
            })
            .unwrap();
        assert!(matches!(
            next(&denied_worker).await,
            MixedWorkerReply::Failed { .. }
        ));
        assert!(roots.iter().all(|root| root.join("file").exists()));
        denied_worker.cancel();
        assert!(matches!(
            next(&denied_worker).await,
            MixedWorkerReply::Closed { error: None }
        ));
        let denied_recorded = denied_sessions.lock().unwrap().clone();
        assert_eq!(denied_recorded.len(), 2);
        for session in denied_recorded {
            assert!(client.selection_close(&session).await.is_err());
        }
        let sessions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let refreshed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let refresh_capture = refreshed.clone();
        let docker_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let docker_capture = docker_calls.clone();
        let worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            scopes,
            authorized_local_roots: roots
                .iter()
                .map(|root| NativeCleanupRoot::capture(root).unwrap())
                .collect(),
            docker: MixedDockerInput::Owned(vec![DockerObject::dangling_test_image(
                "worker-union",
            )]),
            expected_docker: 1,
            engine: DockerEngine::default(),
            refresh: Box::new(move |root| {
                refresh_capture.lock().unwrap().push(root.to_owned());
                Ok(())
            }),
            test_remove: Some(Box::new(move |_| {
                docker_capture.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::cleanup::CleanupOutcome::Removed
            })),
            test_sessions: Some(sessions.clone()),
            test_stage_probe: None,
            test_execution_probe: None,
        })
        .unwrap();
        let mut widget = match next(&worker).await {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected union review"),
        };
        worker.submit(widget.initial_request()).unwrap();
        let page = match next(&worker).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected union page"),
        };
        assert_eq!((page.total, page.rows.len()), (2, 2));
        let labels: Vec<_> = page
            .rows
            .iter()
            .map(|row| row.label_for_test().to_string_lossy().into_owned())
            .collect();
        assert!(
            labels
                .iter()
                .any(|label| label.starts_with("[1:one] ") && label.ends_with("file")),
            "{labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|label| label.starts_with("[2:two] ") && label.ends_with("file")),
            "{labels:?}"
        );
        assert!(
            labels
                .iter()
                .all(|label| !label.contains(temp.path().to_string_lossy().as_ref()))
        );
        assert!(labels[0].starts_with("[2:two] "), "{labels:?}");
        widget.set_page(page).unwrap();
        let mut input = Input::new(false);
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Char('s'))))
            .unwrap();
        let page = match next(&worker).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected reverse selection order"),
        };
        assert!(
            page.rows[0]
                .label_for_test()
                .to_string_lossy()
                .starts_with("[1:one] ")
        );
        widget.set_page(page).unwrap();
        assert_eq!(
            widget.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert_eq!(
            widget.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(roots.iter().all(|root| root.join("file").exists()));
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Char('p'))))
            .unwrap();
        match next(&worker).await {
            MixedWorkerReply::Mode {
                review_id,
                request_id,
                mode,
                estimate,
            } => widget
                .set_mode(review_id, request_id, mode, estimate)
                .unwrap(),
            _ => panic!("expected permanent mode"),
        }
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Char('y')));
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Enter)))
            .unwrap();
        let request = match next(&worker).await {
            MixedWorkerReply::Results {
                review_id,
                request_id,
                execution_error,
                refresh_error,
                docker_error,
                close_error,
            } => {
                assert!(docker_error.is_none() && close_error.is_none());
                widget
                    .show_results(review_id, request_id, execution_error, refresh_error)
                    .unwrap()
            }
            _ => panic!("expected union results"),
        };
        worker.submit(request).unwrap();
        match next(&worker).await {
            MixedWorkerReply::Page(page) => assert_eq!((page.total, page.rows.len()), (2, 2)),
            _ => panic!("expected union result page"),
        }
        assert!(roots.iter().all(|root| !root.join("file").exists()));
        assert_eq!(*refreshed.lock().unwrap(), roots);
        assert_eq!(docker_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let recorded = sessions.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        for session in recorded {
            assert!(client.selection_close(&session).await.is_err());
        }
        worker.cancel();
        assert!(matches!(
            next(&worker).await,
            MixedWorkerReply::Closed { error: None }
        ));
        let failed_sessions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failure_entered = Arc::new(tokio::sync::Notify::new());
        let failure_barrier = Arc::new(std::sync::Barrier::new(2));
        let entered_probe = failure_entered.clone();
        let barrier_probe = failure_barrier.clone();
        let stage_count = std::sync::atomic::AtomicUsize::new(0);
        let failed_worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            scopes: failure_scopes,
            authorized_local_roots: roots
                .iter()
                .map(|root| NativeCleanupRoot::capture(root).unwrap())
                .collect(),
            docker: MixedDockerInput::Owned(Vec::new()),
            expected_docker: 0,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| panic!("failed load must not refresh")),
            test_remove: None,
            test_sessions: Some(failed_sessions.clone()),
            test_stage_probe: Some(Arc::new(move || {
                if stage_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    entered_probe.notify_one();
                    barrier_probe.wait();
                }
            })),
            test_execution_probe: None,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), failure_entered.notified())
            .await
            .unwrap();
        let recorded_failure = failed_sessions.lock().unwrap().clone();
        assert_eq!(recorded_failure.len(), 2);
        client.selection_close(&recorded_failure[0]).await.unwrap();
        let scan = index_handle
            .scan(&roots[0], |_| ControlFlow::Continue(()))
            .unwrap();
        index_handle.commit(&[scan]).unwrap();
        failure_barrier.wait();
        match next(&failed_worker).await {
            MixedWorkerReply::Failed { error, .. } => {
                assert!(error.contains("selection session is unavailable"))
            }
            _ => panic!("expected evidence and close failure"),
        }
        for session in recorded_failure {
            assert!(client.selection_close(&session).await.is_err());
        }
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn union_worker_reconciles_both_roots_and_publishes_commits() {
        exercise_managed_union(false).await;
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn union_worker_refuses_unconfigured_index_alias_before_mutation() {
        exercise_managed_union(true).await;
    }

    async fn exercise_managed_union(alias: bool) {
        use crate::{
            api::StreamEvent,
            daemon::{RefreshHandle, RefreshRequest, Runtime, Settings},
        };
        struct Managed(RefreshHandle);
        impl Refresh for Managed {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.roots()
            }
            fn request(&self, root: &Path) -> RefreshReply {
                match self.0.request_refresh(root) {
                    RefreshRequest::Queued => RefreshReply::Queued,
                    RefreshRequest::AlreadyPending => RefreshReply::AlreadyPending,
                    RefreshRequest::Fresh => RefreshReply::Fresh,
                    RefreshRequest::UnknownRoot | RefreshRequest::Stopping => RefreshReply::Busy,
                }
            }
            fn reconcile(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> bool {
                self.0.reconcile_after_mutation(root, completion)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| {
                let root = temp.path().join(name);
                fs::create_dir(&root).unwrap();
                fs::write(root.join("file"), b"disposable").unwrap();
                if alias {
                    fs::canonicalize(root).unwrap()
                } else {
                    dunce::canonicalize(root).unwrap()
                }
            })
            .collect();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let handle = RefreshHandle::new(roots.clone()).unwrap();
        let api = Api::new(index.clone(), Arc::new(Managed(handle.clone()))).unwrap();
        let publish = api.clone();
        let (progress, events) = std::sync::mpsc::channel();
        let _daemon = Runtime::start(
            index.clone(),
            Settings {
                roots: roots.clone(),
                state_directory: Some(fs::canonicalize(temp.path()).unwrap()),
                ..Settings::default()
            },
            handle,
            move |commits| publish.publish(commits).map_err(Into::into),
            move |event| {
                let _ = progress.send(event);
            },
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut completed = std::collections::BTreeSet::new();
        while completed.len() < roots.len() {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("initial managed scans");
            if !event.active && event.error.is_none() && event.last_completed.is_some() {
                completed.insert(event.root);
            }
        }
        let read = index.read().unwrap();
        let revision = read.watermark();
        let original = roots
            .iter()
            .map(|root| {
                let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
                let entry = read
                    .by_path(root, &root.join("file"))
                    .unwrap()
                    .unwrap()
                    .entry;
                assert!(root_entry.object.is_some() && entry.object.is_some());
                (root_entry, entry)
            })
            .collect::<Vec<_>>();
        drop(read);
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let mut stream = client.subscribe(revision).await.unwrap();
        // A live daemon can advance its watermark while opening a review.
        // Rebuild the frozen marks only after confirming every selected object
        // and root still match the original test selection. A conflict must
        // never authorize the stale attempt.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let (worker, mut widget) = loop {
            let read = index.read().unwrap();
            let current = read.watermark();
            let mut scopes = Vec::new();
            for (root, (original_root, original_entry)) in roots.iter().zip(&original) {
                let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
                let entry = read
                    .by_path(root, &root.join("file"))
                    .unwrap()
                    .unwrap()
                    .entry;
                assert_eq!(
                    (root_entry.id, root_entry.object),
                    (original_root.id, original_root.object)
                );
                assert_eq!(
                    (entry.id, entry.object, entry.kind, entry.created_at),
                    (
                        original_entry.id,
                        original_entry.object,
                        original_entry.kind,
                        original_entry.created_at
                    )
                );
                let mut marks = IndexedMarks::new(temp.path(), root, current).unwrap();
                marks
                    .append(
                        root,
                        current,
                        &[SelectionMark {
                            path: entry.path,
                            object: entry.object,
                            kind: entry.kind,
                            created: entry.created_at,
                        }],
                    )
                    .unwrap();
                scopes.push(IndexedScopeMarks {
                    root: root_entry,
                    marks,
                });
            }
            drop(read);
            let worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
                directory: temp.path().to_owned(),
                client: client.clone(),
                scopes,
                authorized_local_roots: roots
                    .iter()
                    .map(|root| NativeCleanupRoot::capture(root).unwrap())
                    .collect(),
                docker: MixedDockerInput::Owned(Vec::new()),
                expected_docker: 0,
                engine: DockerEngine::default(),
                refresh: indexed_refresh_callback(client.clone()),
                test_remove: None,
                test_sessions: None,
                test_stage_probe: None,
                test_execution_probe: None,
            })
            .unwrap();
            match next(&worker).await {
                MixedWorkerReply::Ready(widget) => break (worker, widget),
                MixedWorkerReply::Failed { error, .. }
                    if matches!(
                        error.as_str(),
                        "API returned 409: index watermark changed; restart the query"
                            | "selection start rejected: API returned 409: index watermark changed; restart the query"
                            | "API returned 409: index watermark changed; restart the query; close: None"
                            | "selection start rejected: API returned 409: index watermark changed; restart the query; close: None"
                    ) =>
                {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "review kept conflicting: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                MixedWorkerReply::Failed { error, .. } => panic!("expected review: {error}"),
                MixedWorkerReply::Closed { error } => {
                    panic!("review closed before ready: {error:?}")
                }
                _ => panic!("expected review"),
            }
        };
        worker.submit(widget.initial_request()).unwrap();
        let page = match next(&worker).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected targets"),
        };
        widget.set_page(page).unwrap();
        let mut input = Input::new(false);
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Char('p'))))
            .unwrap();
        match next(&worker).await {
            MixedWorkerReply::Mode {
                review_id,
                request_id,
                mode,
                estimate,
            } => widget
                .set_mode(review_id, request_id, mode, estimate)
                .unwrap(),
            _ => panic!("expected mode"),
        }
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Char('y')));
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Enter)))
            .unwrap();
        if alias {
            match next(&worker).await {
                MixedWorkerReply::Failed { error, .. } => {
                    assert!(error.contains("exact configured refresh scope"))
                }
                _ => panic!("expected retained alias refusal"),
            }
            assert!(roots.iter().all(|root| root.join("file").exists()));
            assert!(matches!(
                next(&worker).await,
                MixedWorkerReply::Closed { error: None }
            ));
            server.abort();
            return;
        }
        match next(&worker).await {
            MixedWorkerReply::Results {
                execution_error,
                refresh_error,
                docker_error,
                close_error,
                ..
            } => {
                assert!(
                    execution_error.is_none()
                        && refresh_error.is_none()
                        && docker_error.is_none()
                        && close_error.is_none(),
                    "execution={execution_error:?}, refresh={refresh_error:?}, docker={docker_error:?}, close={close_error:?}"
                );
            }
            _ => panic!("expected results"),
        }
        assert!(roots.iter().all(|root| !root.join("file").exists()));
        let read = index.read().unwrap();
        assert!(
            roots
                .iter()
                .all(|root| read.by_path(root, &root.join("file")).unwrap().is_none())
        );
        let refreshed = read.watermark();
        assert!(refreshed > revision);
        drop(read);
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match stream.recv().await.unwrap() {
                    StreamEvent::Commit { commit } if commit.revision >= refreshed => break,
                    StreamEvent::Resnapshot { reason, .. } => {
                        panic!("unexpected stream gap: {reason:?}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        worker.cancel();
        assert!(matches!(
            next(&worker).await,
            MixedWorkerReply::Closed { error: None }
        ));
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn indexed_refresh_callback_uses_forced_reconciliation_inside_runtime() {
        struct ForcedRefresh {
            root: PathBuf,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Refresh for ForcedRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                panic!("cleanup must not use the cached refresh route")
            }
            fn reconcile(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> bool {
                assert_eq!(root, self.root);
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                completion.send(Ok(())).unwrap();
                true
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let index = Index::open(temp.path().join("index")).unwrap();
        let api = Api::new(
            index,
            Arc::new(ForcedRefresh {
                root: root.clone(),
                calls: calls.clone(),
            }),
        )
        .unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let mut refresh = indexed_refresh_callback(client);
        refresh(&root).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn worker_pages_mixed_plan_and_closes_cancelled_session() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let file = root.join("fixture");
        fs::write(&file, b"disposable").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &file).unwrap().unwrap().entry;
        let revision = read.watermark();
        drop(read);
        let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let session = client
            .selection_start(&SelectionStart {
                root: root.clone(),
                root_identity: root_entry.object,
                watermark: revision,
            })
            .await
            .unwrap();
        let selection_mark = SelectionMark {
            path: entry.path,
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
        };
        client
            .selection_append(&SelectionAppend {
                session: session.session.clone(),
                offset: 0,
                marks: vec![selection_mark.clone()],
            })
            .await
            .unwrap();
        let summary = client.selection_finish(&session).await.unwrap();
        let cancel_session = client
            .selection_start(&SelectionStart {
                root: root.clone(),
                root_identity: root_entry.object,
                watermark: revision,
            })
            .await
            .unwrap();
        client
            .selection_append(&SelectionAppend {
                session: cancel_session.session.clone(),
                offset: 0,
                marks: vec![selection_mark.clone()],
            })
            .await
            .unwrap();
        let cancel_summary = client.selection_finish(&cancel_session).await.unwrap();
        let mut cancel_docker = IndexedDockerMarks::new(temp.path()).unwrap();
        cancel_docker
            .append(&[DockerObject::dangling_test_image("cancel-fixture")])
            .unwrap();
        cancel_docker.freeze(1).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered_probe, barrier_probe, count_probe) =
            (entered.clone(), barrier.clone(), count.clone());
        let cancel_worker = MixedReviewWorker::start(MixedWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            session: cancel_session.clone(),
            summary: cancel_summary,
            local_root: Some(NativeCleanupRoot::capture(&root).unwrap()),
            docker: cancel_docker,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| Ok(())),
            reason: Box::new(|_| "selected".into()),
            test_remove: None,
            test_probe: Some(Arc::new(move || {
                if count_probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
                    entered_probe.notify_one();
                    barrier_probe.wait();
                }
            })),
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "local-review barrier timed out; worker phase: {}; evidence checks: {}",
                    cancel_worker.test_phase(),
                    count.load(std::sync::atomic::Ordering::SeqCst)
                )
            });
        cancel_worker.cancel();
        barrier.wait();
        match next_phase(&cancel_worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Closed { error: None } => (),
            _ => panic!("expected cancelled local review to close"),
        }
        assert!(client.selection_close(&cancel_session).await.is_err());
        assert!(file.exists());
        let confirm_session = client
            .selection_start(&SelectionStart {
                root: root.clone(),
                root_identity: root_entry.object,
                watermark: revision,
            })
            .await
            .unwrap();
        client
            .selection_append(&SelectionAppend {
                session: confirm_session.session.clone(),
                offset: 0,
                marks: vec![selection_mark.clone()],
            })
            .await
            .unwrap();
        let confirm_summary = client.selection_finish(&confirm_session).await.unwrap();
        let measured_evidence =
            IndexedEvidence::from_session(temp.path(), &client, &confirm_session, &confirm_summary)
                .await
                .unwrap();
        let measured_root = NativeCleanupRoot::capture(&root).unwrap();
        let measured_review =
            IndexedReview::new(measured_evidence, revision, Some(&measured_root)).unwrap();
        let checks = std::sync::atomic::AtomicUsize::new(0);
        measured_review
            .revalidate_cancellable(revision, &|| {
                checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            })
            .unwrap();
        let second_walk_check = checks.load(std::sync::atomic::Ordering::SeqCst) + 2;
        drop(measured_review);
        let mut confirm_docker = IndexedDockerMarks::new(temp.path()).unwrap();
        confirm_docker
            .append(&[DockerObject::dangling_test_image("confirm-fixture")])
            .unwrap();
        confirm_docker.freeze(1).unwrap();
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirm_entered = Arc::new(tokio::sync::Notify::new());
        let confirm_barrier = Arc::new(std::sync::Barrier::new(2));
        let confirm_checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe_checks = confirm_checks.clone();
        let (armed_probe, entered_probe, barrier_probe) = (
            armed.clone(),
            confirm_entered.clone(),
            confirm_barrier.clone(),
        );
        let confirm_worker = MixedReviewWorker::start(MixedWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            session: confirm_session.clone(),
            summary: confirm_summary,
            local_root: Some(NativeCleanupRoot::capture(&root).unwrap()),
            docker: confirm_docker,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| Ok(())),
            reason: Box::new(|_| "selected".into()),
            test_remove: Some(Box::new(|_| {
                panic!("cancelled review must not remove Docker objects")
            })),
            test_probe: Some(Arc::new(move || {
                if armed_probe.load(std::sync::atomic::Ordering::SeqCst)
                    && probe_checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        == second_walk_check
                {
                    armed_probe.store(false, std::sync::atomic::Ordering::SeqCst);
                    entered_probe.notify_one();
                    barrier_probe.wait();
                }
            })),
        })
        .unwrap();
        let confirm_widget = match next_phase(&confirm_worker, concat!(file!(), ":", line!())).await
        {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected confirmation review"),
        };
        let confirm_id = confirm_widget.review_id();
        confirm_worker
            .submit(confirm_widget.initial_request())
            .unwrap();
        assert!(matches!(
            next_phase(&confirm_worker, concat!(file!(), ":", line!())).await,
            MixedWorkerReply::Page(_)
        ));
        confirm_worker
            .submit(IndexedReviewEvent::Mode {
                review_id: confirm_id,
                request_id: 1,
                mode: CleanupMode::Permanent,
            })
            .unwrap();
        assert!(matches!(
            next_phase(&confirm_worker, concat!(file!(), ":", line!())).await,
            MixedWorkerReply::Mode { .. }
        ));
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        confirm_worker
            .submit(IndexedReviewEvent::Confirm {
                review_id: confirm_id,
                request_id: 2,
                mode: CleanupMode::Permanent,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), confirm_entered.notified())
            .await
            .unwrap();
        confirm_worker.cancel();
        confirm_barrier.wait();
        assert!(confirm_checks.load(std::sync::atomic::Ordering::SeqCst) > second_walk_check);
        assert!(matches!(
            next_phase(&confirm_worker, concat!(file!(), ":", line!())).await,
            MixedWorkerReply::Closed { error: None }
        ));
        assert!(client.selection_close(&confirm_session).await.is_err());
        assert!(file.exists());
        let mut docker = IndexedDockerMarks::new(temp.path()).unwrap();
        let marks: Vec<_> = (0..130)
            .map(|n| DockerObject::dangling_test_image(&format!("fixture-{n}")))
            .collect();
        for batch in marks.chunks(100) {
            docker.append(batch).unwrap();
        }
        docker.freeze(130).unwrap();
        let worker = MixedReviewWorker::start(MixedWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            session: session.clone(),
            summary,
            local_root: Some(NativeCleanupRoot::capture(&root).unwrap()),
            docker,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| Ok(())),
            reason: Box::new(|_| "selected".into()),
            test_remove: None,
            test_probe: None,
        })
        .unwrap();
        let mut widget = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected ready"),
        };
        worker.submit(widget.initial_request()).unwrap();
        let page = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected target page"),
        };
        worker.submit(widget.initial_request()).unwrap();
        match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Failed { .. } => (),
            _ => panic!("replayed request should fail"),
        }
        widget.set_page(page).unwrap();
        let mut input = Input::new(false);
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Tab)))
            .unwrap();
        let page = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected Docker page"),
        };
        assert_eq!((page.offset, page.rows.len(), page.total), (0, 128, 130));
        widget.set_page(page).unwrap();
        worker
            .submit(widget.event(&mut input, &key(KeyCode::PageDown)))
            .unwrap();
        let page = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected final Docker page"),
        };
        assert_eq!((page.offset, page.rows.len()), (128, 2));
        widget.set_page(page).unwrap();
        worker
            .submit(widget.event(&mut input, &key(KeyCode::PageUp)))
            .unwrap();
        let page = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected preceding Docker page"),
        };
        assert_eq!((page.offset, page.rows.len()), (0, 128));
        widget.set_page(page).unwrap();
        assert_eq!(
            widget.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert_eq!(
            widget.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        worker.cancel();
        match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Closed { error: None } => (),
            _ => panic!("expected clean close"),
        }
        assert!(client.selection_close(&session).await.is_err());
        assert!(file.exists());
        let mut union = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        union.append(&root, revision, &[selection_mark]).unwrap();
        let removed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let removed_callback = removed.clone();
        let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let checks_callback = checks.clone();
        let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refresh_callback = refreshes.clone();
        let staged = MixedReviewWorker::start_from_marks(UnstagedMixedWorkerConfig {
            directory: temp.path().to_owned(),
            client: client.clone(),
            marks: union,
            root_identity: root_entry.object,
            local_root: Some(NativeCleanupRoot::capture(&root).unwrap()),
            docker: MixedDockerInput::Owned(marks),
            expected_docker: 130,
            engine: DockerEngine::default(),
            refresh: Box::new(move |_| {
                refresh_callback.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }),
            reason: Box::new(|_| "selected".into()),
            test_remove: Some(Box::new(move |_| {
                removed_callback.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::cleanup::CleanupOutcome::Removed
            })),
            test_probe: Some(Arc::new(move || {
                checks_callback.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })),
        })
        .unwrap();
        let mut widget = match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected staged review"),
        };
        staged.submit(widget.initial_request()).unwrap();
        match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => {
                assert_eq!(page.total, 1);
                widget.set_page(page).unwrap();
            }
            _ => panic!("expected staged target"),
        }
        staged
            .submit(widget.event(&mut input, &key(KeyCode::Char('p'))))
            .unwrap();
        match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Mode {
                review_id,
                request_id,
                mode,
                estimate,
            } => widget
                .set_mode(review_id, request_id, mode, estimate)
                .unwrap(),
            _ => panic!("expected mode acknowledgement"),
        }
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Char('y')));
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
        let checks_before_confirm = checks.load(std::sync::atomic::Ordering::SeqCst);
        staged
            .submit(widget.event(&mut input, &key(KeyCode::Enter)))
            .unwrap();
        let request = match next_with_progress(&staged, "mixed execution", &|| {
            removed.load(std::sync::atomic::Ordering::SeqCst)
        }, &|| format!("evidence checks since confirm: {}; filesystem target exists: {}; refresh calls: {}", checks.load(std::sync::atomic::Ordering::SeqCst).saturating_sub(checks_before_confirm), file.exists(), refreshes.load(std::sync::atomic::Ordering::SeqCst)))
        .await
        {
            MixedWorkerReply::Results {
                review_id,
                request_id,
                execution_error,
                refresh_error,
                docker_error,
                close_error,
            } => {
                assert!(docker_error.is_none());
                assert!(close_error.is_none());
                widget
                    .show_results(review_id, request_id, execution_error, refresh_error)
                    .unwrap()
            }
            _ => panic!("expected mixed results"),
        };
        staged.submit(request).unwrap();
        let page = match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected filesystem results"),
        };
        widget.set_page(page).unwrap();
        staged
            .submit(widget.event(&mut input, &key(KeyCode::Char('i'))))
            .unwrap();
        let names = match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected per-name results"),
        };
        assert_eq!((names.total, names.rows.len()), (1, 1));
        widget.set_page(names).unwrap();
        staged
            .submit(widget.event(&mut input, &key(KeyCode::Backspace)))
            .unwrap();
        let page = match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected result parent"),
        };
        widget.set_page(page).unwrap();
        staged
            .submit(widget.event(&mut input, &key(KeyCode::Tab)))
            .unwrap();
        match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => assert_eq!((page.total, page.rows.len()), (130, 128)),
            _ => panic!("expected Docker results"),
        }
        assert_eq!(removed.load(std::sync::atomic::Ordering::SeqCst), 130);
        staged.cancel();
        match next_phase(&staged, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Closed { error: None } => (),
            _ => panic!("expected staged close"),
        }
        assert!(!file.exists());
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_during_staging_closes_known_session() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let revision = Revision(5);
        let mut marks = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        marks
            .append(
                &root,
                revision,
                &[SelectionMark {
                    path: root.join("fixture"),
                    object: None,
                    kind: crate::snapshot::EntryKind::File,
                    created: None,
                }],
            )
            .unwrap();
        let arrived = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let notice = arrived.clone();
        let closed_flag = closed.clone();
        let routes = axum::Router::new()
            .route(
                "/v1/selection/start",
                axum::routing::post(|| async {
                    axum::Json(SelectionSession {
                        session: "fixture".into(),
                        instance: None,
                    })
                }),
            )
            .route(
                "/v1/selection/append",
                axum::routing::post(move || {
                    let notice = notice.clone();
                    async move {
                        notice.notify_one();
                        std::future::pending::<axum::Json<bool>>().await
                    }
                }),
            )
            .route(
                "/v1/selection/close",
                axum::routing::post(move || {
                    let closed = closed_flag.clone();
                    async move {
                        closed.store(true, Ordering::SeqCst);
                        axum::Json(true)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let worker = MixedReviewWorker::start_from_marks(UnstagedMixedWorkerConfig {
            directory: temp.path().into(),
            client,
            marks,
            root_identity: None,
            local_root: None,
            docker: MixedDockerInput::Owned(vec![DockerObject::dangling_test_image("fixture")]),
            expected_docker: 1,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| Ok(())),
            reason: Box::new(|_| "selected".into()),
            test_remove: None,
            test_probe: None,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), arrived.notified())
            .await
            .unwrap();
        worker.cancel();
        match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Closed { error: None } => (),
            _ => panic!("expected clean stage close"),
        }
        assert!(closed.load(Ordering::SeqCst));
        server.abort();
    }

    #[tokio::test]
    async fn unconfirmed_close_is_reported() {
        let routes = axum::Router::new().route(
            "/v1/selection/close",
            axum::routing::post(|| async { axum::Json(false) }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let session = SelectionSession {
            session: "fixture".into(),
            instance: None,
        };
        assert_eq!(
            close_session(&client, &session).await.as_deref(),
            Some("selection close was not confirmed")
        );
        server.abort();
    }

    #[tokio::test]
    async fn filesystem_only_plan_executes_and_empty_union_requires_provider_review() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let file = root.join("single-file");
        fs::write(&file, b"disposable").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &file).unwrap().unwrap().entry;
        let revision = read.watermark();
        let mut marks = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        marks
            .append_with_reasons(
                &root,
                revision,
                &[crate::cleanup::IndexedMarkWithReasons {
                    mark: SelectionMark {
                        path: entry.path,
                        object: entry.object,
                        kind: entry.kind,
                        created: entry.created_at,
                    },
                    reasons: vec!["Old cache candidate".into(), "Selected type".into()],
                }],
            )
            .unwrap();
        drop(read);
        let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let config = |marks, docker, expected_docker| UnstagedMixedWorkerConfig {
            directory: temp.path().into(),
            client: client.clone(),
            marks,
            root_identity: root_entry.object,
            local_root: None,
            docker: MixedDockerInput::Owned(docker),
            expected_docker,
            engine: DockerEngine::default(),
            refresh: Box::new(|_| Ok(())),
            reason: Box::new(|_| "selected".into()),
            test_remove: Some(Box::new(|_| panic!("no Docker action expected"))),
            test_probe: None,
        };
        let empty = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        let docker_only = MixedReviewWorker::start_from_marks(config(
            empty,
            vec![DockerObject::dangling_test_image("fixture")],
            1,
        ))
        .unwrap();
        match next_phase(&docker_only, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Failed { error, .. } => {
                assert!(error.contains("filesystem selection is empty"))
            }
            _ => panic!("Docker-only selection must use provider review"),
        }
        assert!(file.exists());
        let invalid = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        let invalid_worker = MixedReviewWorker::start_from_local_marks(
            config(invalid, vec![], 0),
            root.join("missing"),
        )
        .unwrap();
        match next_phase(&invalid_worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Failed { error, .. } => {
                assert!(error.contains("local cleanup root could not be verified"));
            }
            _ => panic!("invalid native root must fail before staging"),
        }
        let worker =
            MixedReviewWorker::start_from_local_marks(config(marks, vec![], 0), root.clone())
                .unwrap();
        let mut widget = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected filesystem review"),
        };
        worker.submit(widget.initial_request()).unwrap();
        let page = match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected filesystem page"),
        };
        widget.set_page(page).unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 160, 20);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        widget.draw(
            area,
            &mut buffer,
            ratatui::style::Style::default(),
            crate::map::Glyphs::Utf8,
        );
        let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("Old cache candidate"));
        assert!(rendered.contains("Selected type"));
        let mut input = Input::new(false);
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Char('p'))))
            .unwrap();
        match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Mode {
                review_id,
                request_id,
                mode,
                estimate,
            } => widget
                .set_mode(review_id, request_id, mode, estimate)
                .unwrap(),
            _ => panic!("expected mode"),
        }
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Enter));
        assert!(file.exists(), "default No must preserve the file");
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Char('y')));
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Enter)))
            .unwrap();
        match next_phase(&worker, concat!(file!(), ":", line!())).await {
            MixedWorkerReply::Results {
                execution_error: None,
                refresh_error: None,
                docker_error: None,
                close_error: None,
                ..
            } => (),
            _ => panic!("expected successful filesystem-only cleanup"),
        }
        assert!(!file.exists());
        worker.cancel();
        assert!(matches!(
            next_phase(&worker, concat!(file!(), ":", line!())).await,
            MixedWorkerReply::Closed { error: None }
        ));
        server.abort();
    }

    #[test]
    fn overlapping_marks_keep_reasons_on_target_and_member_pages() {
        use crate::{cleanup::IndexedMarkWithReasons, index::selection::SelectionStage};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        let folder = root.join("folder");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("file");
        fs::write(&file, b"fixture").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let folder_entry = read.by_path(&root, &folder).unwrap().unwrap().entry;
        let file_entry = read.by_path(&root, &file).unwrap().unwrap().entry;
        let revision = read.watermark();
        let to_mark = |entry: &crate::snapshot::Entry| SelectionMark {
            path: entry.path.clone(),
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
        };
        let mut union = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        union
            .append_with_reasons(
                &root,
                revision,
                &[
                    IndexedMarkWithReasons {
                        mark: to_mark(&folder_entry),
                        reasons: vec!["Folder candidate".into()],
                    },
                    IndexedMarkWithReasons {
                        mark: to_mark(&file_entry),
                        reasons: vec!["Child candidate".into()],
                    },
                ],
            )
            .unwrap();
        let mut stage =
            SelectionStage::new(temp.path(), root.clone(), root_entry.object, revision).unwrap();
        stage.append(0, &union.page(0, 2).unwrap()).unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        let review = IndexedReview::new(evidence, revision, None).unwrap();
        let mut docker = IndexedDockerMarks::new(temp.path()).unwrap();
        docker.freeze(0).unwrap();
        let plan = MixedIndexedReview::new(review, docker).unwrap();
        let mut widget = IndexedCleanupReview::from_mixed_plan(&plan, Bytes::Unknown).unwrap();
        let id = widget.review_id();
        let (targets, _) = make_page(
            Some(&plan),
            None,
            &|_| "generic".into(),
            Some(&union),
            revision,
            id,
            0,
            IndexedPageKind::Targets,
            IndexedPageDirection::First,
            None,
            SortOrder::SelectedFirst,
        )
        .unwrap();
        assert_eq!(targets.total, 1);
        widget.set_page(targets).unwrap();
        let render = |widget: &IndexedCleanupReview| {
            let area = ratatui::layout::Rect::new(0, 0, 180, 20);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            widget.draw(
                area,
                &mut buffer,
                ratatui::style::Style::default(),
                crate::map::Glyphs::Utf8,
            );
            buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let rendered = render(&widget);
        assert!(rendered.contains("folder"));
        assert!(
            union
                .reasons(&folder_entry.path)
                .unwrap()
                .contains(&"Folder candidate".to_owned())
        );
        assert!(
            union
                .reasons(&file_entry.path)
                .unwrap()
                .contains(&"Child candidate".to_owned())
        );
    }
}
