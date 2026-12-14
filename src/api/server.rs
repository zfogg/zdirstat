use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, MatchedPath, Query as Parameters, Request, State, WebSocketUpgrade,
        rejection::JsonRejection,
        ws::{Message, WebSocket},
    },
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bincode::Options;
use opentelemetry::trace::FutureExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Semaphore, watch},
    time::{Instant, sleep_until, timeout},
};

use super::{
    ForceRefreshState, ForceRefreshStatus, ForceRefreshTicket, Gap, MAX_QUERY_PAGE,
    PATH_FORMAT_HEADER, PageFilter, Progress, Query, QueryRequest, QueryResult, ReconcileReply,
    ReconcileRequest, Refresh, RefreshPhase, RefreshReply, RootRequest, RootStatus, SearchRequest,
    SnapshotData, SnapshotResponse, Status, StreamAck, StreamEvent, codec::path::FORMAT,
    listener::Token,
};
use crate::{
    index::{self, Commit, Index, Read, Revision},
    operation_metrics::{Count, Distribution, InFlight, Level, Size},
    query as report,
    telemetry::{self, Context, KeyValue, Severity},
    utils::batcher::MIN_BATCH_INTERVAL,
};

const REPLAY_LIMIT: u64 = 2048;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RECONCILE_WAIT: Duration = REQUEST_TIMEOUT.saturating_sub(Duration::from_secs(10));
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const ACK_TIMEOUT: Duration = Duration::from_secs(10);
const PAGED_ACK_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_UNACKED: usize = 8;
const MAX_CLIENTS: usize = 32;
const MAX_FORCED_REFRESHES: usize = 128;
const UNACKED_BYTES_THRESHOLD: usize = 512 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(15);
pub(super) const MAX_STREAM_MESSAGE: usize = 16 * 1024 * 1024;
static RESPONSES: Count = Count::new("zdirstat.http.server.responses", "{response}");
static READER_WAIT: Distribution = Distribution::seconds("zdirstat.http.reader.wait");
static STREAM_CLIENTS: InFlight = InFlight::new("zdirstat.stream.clients", "{connection}");
static STREAM_DELIVERIES: Count = Count::new("zdirstat.stream.deliveries", "{message}");
static STREAM_BYTES: Size = Size::new("zdirstat.stream.message.size", "By");
static STREAM_LAG: Size = Size::new("zdirstat.stream.lag", "{revision}");
static CURRENT_LAG: Level = Level::new("zdirstat.stream.lag.current", "{revision}");
static STREAM_ACK_DELAY: Distribution = Distribution::seconds("zdirstat.stream.ack.duration");
static STREAM_GAPS: Count = Count::new("zdirstat.stream.resnapshots", "{request}");
static STREAM_DISCONNECTS: Count = Count::new("zdirstat.stream.disconnects", "{connection}");

#[derive(Clone)]
pub struct Api {
    inner: Arc<Shared>,
}

#[derive(Clone)]
pub(super) struct WeakApi(std::sync::Weak<Shared>);

impl WeakApi {
    pub(super) fn upgrade(&self) -> Option<Api> {
        self.0.upgrade().map(|inner| Api { inner })
    }
}

struct Shared {
    index: Index,
    refresh: Arc<dyn Refresh>,
    published: watch::Sender<Revision>,
    progress: watch::Sender<BTreeMap<PathBuf, Arc<Progress>>>,
    preview: watch::Sender<Option<Arc<PreviewFrame>>>,
    preview_pages: crate::index::preview::PreviewRegistry,
    preview_gate: Mutex<()>,
    preview_producer: u64,
    forced: Mutex<BTreeMap<u64, ForceRefreshStatus>>,
    force_instance: String,
    shutdown: watch::Sender<bool>,
    streams: Arc<Semaphore>,
    stream_lags: Mutex<[Option<(u64, u64)>; MAX_CLIENTS]>,
    readers: Arc<Semaphore>,
    selections: super::selection::Sessions,
    selection_measurements: Arc<Semaphore>,
    type_sessions: super::type_sessions::Sessions,
    candidate_sessions: super::candidate_sessions::Sessions,
    candidate_starts: Arc<Semaphore>,
    semantic_key: [u8; 32],
    #[cfg(test)]
    reconcile_wait: Duration,
    #[cfg(test)]
    search_probe: std::sync::Mutex<Option<tests::SearchProbe>>,
}

struct PreviewFrame {
    generation: u64,
    base: Revision,
    root: PathBuf,
    json: String,
    failed: bool,
    paged: Option<super::ScanPreviewDescriptor>,
}

#[derive(Debug, thiserror::Error)]
#[error("index publication must follow committed revisions in order")]
pub struct PublishError;

// Roots can overlap. A commit to a parent or child root can affect the same
// filesystem paths, so it must invalidate the same provisional scan.
fn preview_roots_unchanged(
    read: &Read,
    root: &std::path::Path,
    base: Revision,
) -> Result<bool, index::Error> {
    for indexed in read.roots()? {
        let overlaps = report::scope_in_root(root, &indexed).is_some()
            || report::scope_in_root(&indexed, root).is_some();
        if overlaps && read.root_revision(&indexed)? > base {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Api {
    // A global revision can advance because a different configured root was
    // committed. Preview data remains valid only if this root has not changed
    // since the scan's base and the database and stream publisher agree.
    fn preview_root_current(&self, root: &std::path::Path, base: Revision) -> io::Result<bool> {
        let read = self.inner.index.read().map_err(io::Error::other)?;
        let published = self.published_revision();
        Ok(base <= published
            && read.watermark() == published
            && preview_roots_unchanged(&read, root, base).map_err(io::Error::other)?
            && self.published_revision() == published)
    }

    /// Publish a provisional page source received over an authenticated local
    /// indexer bridge. No path to its temporary database crosses the bridge.
    pub fn remote_paged_preview(
        &self,
        mut descriptor: super::ScanPreviewDescriptor,
    ) -> io::Result<()> {
        if !self.inner.refresh.roots().contains(&descriptor.root)
            || !self.preview_root_current(&descriptor.root, descriptor.base)?
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "preview source or committed index changed",
            ));
        }
        descriptor.instance = self.inner.force_instance.clone();
        let json = serde_json::to_string(&StreamEvent::Preview {
            generation: descriptor.generation,
            instance: descriptor.instance.clone(),
            base: descriptor.base,
            root: descriptor.root.clone(),
            snapshot: None,
            paged: Some(descriptor.clone()),
            problem: None,
        })
        .map_err(io::Error::other)?;
        let _gate = self
            .inner
            .preview_gate
            .lock()
            .map_err(|_| io::Error::other("preview publication unavailable"))?;
        if !self.preview_root_current(&descriptor.root, descriptor.base)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "preview root or committed index changed",
            ));
        }
        if self.inner.preview.borrow().as_ref().is_some_and(|current| {
            current.generation > descriptor.generation
                || current.paged.as_ref().is_some_and(|old| {
                    old.generation == descriptor.generation
                        && old.root == descriptor.root
                        && (old.epoch > descriptor.epoch
                            || (old.epoch == descriptor.epoch
                                && old.revision > descriptor.revision))
                })
        }) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "preview is stale",
            ));
        }
        self.inner.preview.send_replace(Some(Arc::new(PreviewFrame {
            generation: descriptor.generation,
            base: descriptor.base,
            root: descriptor.root.clone(),
            json,
            failed: false,
            paged: Some(descriptor),
        })));
        Ok(())
    }

    pub(super) fn downgrade(&self) -> WeakApi {
        WeakApi(Arc::downgrade(&self.inner))
    }

    #[cfg(test)]
    pub(crate) fn begin_preview_producer(&self) -> io::Result<u64> {
        let _gate = self
            .inner
            .preview_gate
            .lock()
            .map_err(|_| io::Error::other("preview publication unavailable"))?;
        let producer = self.inner.preview_pages.begin_producer()?;
        self.inner.preview.send_if_modified(|current| {
            let Some(frame) = current.as_ref().filter(|frame| frame.paged.is_some()) else {
                return false;
            };
            let json = serde_json::to_string(&StreamEvent::Preview {
                generation: frame.generation,
                instance: self.inner.force_instance.clone(),
                base: frame.base,
                root: frame.root.clone(),
                snapshot: None,
                paged: None,
                problem: None,
            })
            .expect("preview reset encodes");
            *current = Some(Arc::new(PreviewFrame {
                generation: frame.generation,
                base: frame.base,
                root: frame.root.clone(),
                json,
                failed: false,
                paged: None,
            }));
            true
        });
        Ok(producer)
    }

    #[cfg(test)]
    pub(crate) fn register_paged_preview(
        &self,
        producer: u64,
        preview: crate::index::preview::PublishedPreview,
    ) -> io::Result<super::ScanPreviewDescriptor> {
        if !self.preview_root_current(&preview.root, preview.base)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "committed index changed",
            ));
        }
        let descriptor = super::ScanPreviewDescriptor {
            instance: self.inner.force_instance.clone(),
            producer,
            generation: preview.generation,
            epoch: preview.epoch,
            base: preview.base,
            revision: preview.revision,
            root: preview.root.clone(),
        };
        let _gate = self
            .inner
            .preview_gate
            .lock()
            .map_err(|_| io::Error::other("preview publication unavailable"))?;
        if !self.preview_root_current(&preview.root, preview.base)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "preview root or committed index changed",
            ));
        }
        self.inner.preview_pages.publish(producer, preview)?;
        Ok(descriptor)
    }

    fn emit_paged_preview(
        &self,
        producer: u64,
        preview: crate::index::preview::PublishedPreview,
    ) -> io::Result<()> {
        if !self.preview_root_current(&preview.root, preview.base)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "committed index changed",
            ));
        }
        let descriptor = super::ScanPreviewDescriptor {
            instance: self.inner.force_instance.clone(),
            producer,
            generation: preview.generation,
            epoch: preview.epoch,
            base: preview.base,
            revision: preview.revision,
            root: preview.root.clone(),
        };
        let json = serde_json::to_string(&StreamEvent::Preview {
            generation: descriptor.generation,
            instance: descriptor.instance.clone(),
            base: descriptor.base,
            root: descriptor.root.clone(),
            snapshot: None,
            paged: Some(descriptor.clone()),
            problem: None,
        })
        .map_err(io::Error::other)?;
        let _gate = self
            .inner
            .preview_gate
            .lock()
            .map_err(|_| io::Error::other("preview publication unavailable"))?;
        if !self.preview_root_current(&descriptor.root, descriptor.base)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "preview root or committed index changed",
            ));
        }
        self.inner.preview_pages.publish(producer, preview)?;
        self.inner.preview.send_replace(Some(Arc::new(PreviewFrame {
            generation: descriptor.generation,
            base: descriptor.base,
            root: descriptor.root.clone(),
            json,
            failed: false,
            paged: Some(descriptor),
        })));
        Ok(())
    }

    fn retire_paged_preview(
        &self,
        producer: u64,
        root: &std::path::Path,
        generation: u64,
        epoch: Option<u64>,
    ) -> io::Result<()> {
        let _gate = self
            .inner
            .preview_gate
            .lock()
            .map_err(|_| io::Error::other("preview publication unavailable"))?;
        if let Some(epoch) = epoch {
            self.inner
                .preview_pages
                .close_epoch(producer, root, generation, epoch)?;
        } else {
            self.inner
                .preview_pages
                .close_generation(producer, root, generation)?;
        }
        self.inner.preview.send_if_modified(|current| {
            let Some(frame) = current.as_ref().filter(|frame| {
                frame.generation == generation
                    && frame.root == root
                    && frame.paged.as_ref().is_some_and(|paged| {
                        paged.producer == producer && epoch.is_none_or(|epoch| paged.epoch <= epoch)
                    })
            }) else {
                return false;
            };
            let json = serde_json::to_string(&StreamEvent::Preview {
                generation,
                instance: self.inner.force_instance.clone(),
                base: frame.base,
                root: frame.root.clone(),
                snapshot: None,
                paged: None,
                problem: None,
            })
            .expect("preview reset encodes");
            *current = Some(Arc::new(PreviewFrame {
                generation,
                base: frame.base,
                root: frame.root.clone(),
                json,
                failed: false,
                paged: None,
            }));
            true
        });
        Ok(())
    }

    pub fn new(index: Index, refresh: Arc<dyn Refresh>) -> Result<Self, index::Error> {
        let watermark = index.read()?.watermark();
        let preview_pages = crate::index::preview::PreviewRegistry::default();
        let preview_producer = preview_pages.begin_producer().map_err(index::Error::Scan)?;
        let mut semantic_key = [0; 32];
        super::listener::tls_provider()
            .secure_random
            .fill(&mut semantic_key)
            .map_err(|_| index::Error::Invalid("could not initialize replay cursor key"))?;
        let mut force_instance = [0; 16];
        super::listener::tls_provider()
            .secure_random
            .fill(&mut force_instance)
            .map_err(|_| index::Error::Invalid("could not initialize refresh instance"))?;
        Ok(Self {
            inner: Arc::new(Shared {
                index,
                refresh,
                published: watch::channel(watermark).0,
                progress: watch::channel(BTreeMap::new()).0,
                preview: watch::channel(None).0,
                preview_pages,
                preview_gate: Mutex::new(()),
                preview_producer,
                forced: Mutex::new(BTreeMap::new()),
                force_instance: hex::encode(force_instance),
                shutdown: watch::channel(false).0,
                streams: Arc::new(Semaphore::new(MAX_CLIENTS)),
                stream_lags: Mutex::new([None; MAX_CLIENTS]),
                readers: Arc::new(Semaphore::new(16)),
                selections: super::selection::Sessions::default(),
                selection_measurements: Arc::new(Semaphore::new(1)),
                type_sessions: super::type_sessions::Sessions::default(),
                candidate_sessions: super::candidate_sessions::Sessions::default(),
                candidate_starts: Arc::new(Semaphore::new(2)),
                semantic_key,
                #[cfg(test)]
                reconcile_wait: RECONCILE_WAIT,
                #[cfg(test)]
                search_probe: std::sync::Mutex::default(),
            }),
        })
    }

    /// Advance the delivery gate from the IndexWriter publication callback.
    /// The durable journal holds the payload. Repeating an accepted prefix is safe.
    pub fn publish(&self, commits: &[Commit]) -> Result<(), PublishError> {
        self.publish_revisions_iter(commits.iter().map(|commit| commit.revision))
    }

    /// Publish durable revision watermarks without materializing journal payloads.
    pub fn publish_revisions(&self, revisions: &[Revision]) -> Result<(), PublishError> {
        self.publish_revisions_iter(revisions.iter().copied())
    }

    fn publish_revisions_iter(
        &self,
        revisions: impl Iterator<Item = Revision>,
    ) -> Result<(), PublishError> {
        let mut previous = None;
        let mut result = Ok(());
        self.inner.published.send_if_modified(|current| {
            let mut next = *current;
            for revision in revisions {
                if previous.is_some_and(|last| last >= revision) {
                    result = Err(PublishError);
                    return false;
                }
                previous = Some(revision);
                if revision <= *current {
                    continue;
                }
                if next.0.checked_add(1) != Some(revision.0) {
                    result = Err(PublishError);
                    return false;
                }
                next = revision;
            }
            let changed = next != *current;
            *current = next;
            changed
        });
        result
    }

    /// Replace provisional progress for a configured root without changing the index.
    pub fn progress(&self, progress: Progress) {
        let finished = matches!(
            progress.phase,
            super::RefreshPhase::Complete | super::RefreshPhase::Failed
        );
        let finished_root = finished.then(|| progress.root.clone());
        self.inner.progress.send_modify(|roots| {
            roots.insert(progress.root.clone(), Arc::new(progress));
        });
        if let Some(root) = finished_root {
            let Ok(_gate) = self.inner.preview_gate.lock() else {
                return;
            };
            self.inner.preview.send_if_modified(|current| {
                // Paged generations have their own ordered Finished event;
                // progress reports do not identify which generation ended.
                let Some(frame) = current
                    .as_ref()
                    .filter(|frame| frame.root == root && frame.paged.is_none())
                else {
                    return false;
                };
                let (generation, base) = (frame.generation, frame.base);
                let json = serde_json::to_string(&StreamEvent::Preview {
                    generation,
                    instance: self.inner.force_instance.clone(),
                    base,
                    root: root.clone(),
                    snapshot: None,
                    paged: None,
                    problem: None,
                })
                .expect("preview reset encodes");
                *current = Some(Arc::new(PreviewFrame {
                    generation,
                    base,
                    root,
                    json,
                    failed: false,
                    paged: None,
                }));
                true
            });
        }
    }

    /// Publish a bounded ephemeral frame without advancing the committed watermark.
    pub fn preview(&self, preview: crate::daemon::Preview) {
        use crate::daemon::Preview;
        match preview {
            Preview::Paged(preview) => {
                if let Err(error) =
                    self.emit_paged_preview(self.inner.preview_producer, preview.clone())
                {
                    eprintln!("zdirstat could not publish scan preview: {error}");
                    // Retire only a frame from the same epoch that is no newer
                    // than the rejected update. A delayed failure must not
                    // invalidate a later scan or a later fallback epoch.
                    let Ok(_gate) = self.inner.preview_gate.lock() else {
                        return;
                    };
                    let current = self
                        .inner
                        .preview
                        .borrow()
                        .as_ref()
                        .and_then(|frame| frame.paged.clone());
                    if current.as_ref().is_some_and(|frame| {
                        frame.producer == self.inner.preview_producer
                            && frame.root == preview.root
                            && frame.generation == preview.generation
                            && frame.epoch == preview.epoch
                            && frame.base == preview.base
                            && frame.revision <= preview.revision
                    }) {
                        if self
                            .inner
                            .preview_pages
                            .close_epoch(
                                self.inner.preview_producer,
                                &preview.root,
                                preview.generation,
                                preview.epoch,
                            )
                            .is_err()
                        {
                            return;
                        }
                        let json = serde_json::to_string(&StreamEvent::Preview {
                            generation: preview.generation,
                            instance: self.inner.force_instance.clone(),
                            base: preview.base,
                            root: preview.root.clone(),
                            snapshot: None,
                            paged: None,
                            problem: Some("Live scan preview is unavailable".into()),
                        })
                        .expect("preview error encodes");
                        self.inner.preview.send_replace(Some(Arc::new(PreviewFrame {
                            generation: preview.generation,
                            base: preview.base,
                            root: preview.root,
                            json,
                            failed: true,
                            paged: None,
                        })));
                    }
                }
            }
            Preview::ResetEpoch {
                generation,
                epoch,
                root,
            } => {
                if let Err(error) = self.retire_paged_preview(
                    self.inner.preview_producer,
                    &root,
                    generation,
                    Some(epoch),
                ) {
                    eprintln!("zdirstat could not reset scan preview: {error}");
                }
            }
            Preview::Finished { generation, root } => {
                if let Err(error) =
                    self.retire_paged_preview(self.inner.preview_producer, &root, generation, None)
                {
                    eprintln!("zdirstat could not close scan preview: {error}");
                }
            }
            Preview::Snapshot {
                generation,
                base,
                root,
                snapshot,
            } => {
                let event = StreamEvent::Preview {
                    generation,
                    instance: self.inner.force_instance.clone(),
                    base,
                    root: root.clone(),
                    snapshot: Some(Box::new(SnapshotData::from_snapshot(
                        snapshot,
                        None,
                        Vec::new(),
                    ))),
                    paged: None,
                    problem: None,
                };
                let mut frame = CommitFrame(Vec::new());
                match serde_json::to_writer(&mut frame, &event) {
                    Ok(()) => {
                        let json = String::from_utf8(frame.0).expect("JSON is UTF-8");
                        let Ok(_gate) = self.inner.preview_gate.lock() else {
                            return;
                        };
                        if self
                            .inner
                            .preview
                            .borrow()
                            .as_ref()
                            .is_some_and(|current| current.generation > generation)
                        {
                            return;
                        }
                        self.inner.preview.send_replace(Some(Arc::new(PreviewFrame {
                            generation,
                            base,
                            root,
                            json,
                            failed: false,
                            paged: None,
                        })));
                    }
                    Err(error) => {
                        eprintln!(
                            "zdirstat live scan preview exceeds the WebSocket limit: {error}"
                        );
                        self.preview(Preview::Failed {
                            generation,
                            base,
                            root,
                            message: "Live scan preview exceeds the WebSocket message limit".into(),
                        });
                    }
                }
            }
            Preview::Clear { generation } => {
                let Ok(_gate) = self.inner.preview_gate.lock() else {
                    return;
                };
                let paged = self
                    .inner
                    .preview
                    .borrow()
                    .as_ref()
                    .filter(|frame| frame.generation == generation)
                    .and_then(|frame| frame.paged.clone());
                if let Some(paged) = paged {
                    let _ = self.inner.preview_pages.close_generation(
                        paged.producer,
                        &paged.root,
                        generation,
                    );
                }
                self.inner.preview.send_if_modified(|current| {
                    let Some(frame) = current
                        .as_ref()
                        .filter(|frame| frame.generation == generation && !frame.failed)
                    else {
                        return false;
                    };
                    let root = frame.root.clone();
                    let base = frame.base;
                    let json = serde_json::to_string(&StreamEvent::Preview {
                        generation,
                        instance: self.inner.force_instance.clone(),
                        base,
                        root: root.clone(),
                        snapshot: None,
                        paged: None,
                        problem: None,
                    })
                    .expect("preview reset encodes");
                    *current = Some(Arc::new(PreviewFrame {
                        generation,
                        base,
                        root,
                        json,
                        failed: false,
                        paged: None,
                    }));
                    true
                });
            }
            Preview::Failed {
                generation,
                base,
                root,
                message,
            } => {
                let Ok(_gate) = self.inner.preview_gate.lock() else {
                    return;
                };
                if self
                    .inner
                    .preview
                    .borrow()
                    .as_ref()
                    .is_some_and(|current| current.generation > generation)
                {
                    return;
                }
                if self
                    .inner
                    .preview_pages
                    .close_generation(self.inner.preview_producer, &root, generation)
                    .is_err()
                {
                    return;
                }
                let json = serde_json::to_string(&StreamEvent::Preview {
                    generation,
                    instance: self.inner.force_instance.clone(),
                    base,
                    root: root.clone(),
                    snapshot: None,
                    paged: None,
                    problem: Some(message),
                })
                .expect("preview error encodes");
                self.inner.preview.send_replace(Some(Arc::new(PreviewFrame {
                    generation,
                    base,
                    root,
                    json,
                    failed: true,
                    paged: None,
                })));
            }
        }
    }

    pub(super) fn stop(&self) {
        self.inner.shutdown.send_replace(true);
    }

    pub(super) fn stopped(&self) -> bool {
        *self.inner.shutdown.borrow()
    }

    pub(super) fn published_revision(&self) -> Revision {
        *self.inner.published.borrow()
    }

    pub(super) fn routes(&self, token: Option<Token>) -> Router {
        let router = Router::new()
            .route("/v1/status", get(status))
            .route("/v1/snapshot", post(snapshot))
            .route("/v1/query", post(query))
            .route("/v1/index-report", post(index_report))
            .route("/v1/root-query", post(root_query))
            .route("/v1/directory", post(directory_page))
            .route("/v1/scan-preview/page", post(scan_preview_page))
            .route("/v1/candidate-session/start", post(candidate_session_start))
            .route("/v1/candidate-session/build", post(candidate_session_build))
            .route(
                "/v1/candidate-session/rank-start",
                post(candidate_rank_start),
            )
            .route("/v1/candidate-session/rank", post(candidate_rank))
            .route("/v1/candidate-session/lookup", post(candidate_lookup))
            .route(
                "/v1/candidate-session/estimate-start",
                post(candidate_estimate_start),
            )
            .route(
                "/v1/candidate-session/estimate-append",
                post(candidate_estimate_append),
            )
            .route("/v1/candidate-session/estimate", post(candidate_estimate))
            .route(
                "/v1/candidate-session/search-start",
                post(candidate_search_start),
            )
            .route("/v1/candidate-session/search", post(candidate_search))
            .route("/v1/candidate-session/close", post(candidate_session_close))
            .route("/v1/type-summary", post(type_summary))
            .route("/v1/type-session/start", post(type_session_start))
            .route("/v1/type-session/build", post(type_session_build))
            .route("/v1/type-session/rank-start", post(type_rank_start))
            .route("/v1/type-session/rank", post(type_rank))
            .route("/v1/type-session/lookup", post(type_lookup))
            .route("/v1/type-session/close", post(type_session_close))
            .route("/v1/sorted-directory", post(sorted_directory))
            .route("/v1/scoped-search", post(scoped_search))
            .route("/v1/selection/start", post(selection_start))
            .route("/v1/selection/append", post(selection_append))
            .route("/v1/selection/finish", post(selection_finish))
            .route("/v1/selection/finish-page", post(selection_finish_page))
            .route("/v1/selection/page", post(selection_page))
            .route("/v1/selection/inventory", post(selection_inventory))
            .route(
                "/v1/selection/measured-inventory",
                post(selection_measured_inventory),
            )
            .route(
                "/v1/selection/summary-inventory",
                post(selection_summary_inventory),
            )
            .route("/v1/selection/close", post(selection_close))
            .route("/v1/type-members", post(type_members))
            .route("/v1/commit-chunk", post(commit_chunk))
            .route("/v1/semantic-replay", post(semantic_replay))
            .route("/v2/semantic-replay", post(semantic_replay_v2))
            .route(
                "/v1/search",
                post(search).layer(DefaultBodyLimit::max(384 * 1024)),
            )
            .route("/v1/refresh", post(refresh))
            .route("/v1/refresh/force", post(force_refresh))
            .route("/v1/refresh/force-status", post(force_refresh_status))
            .route("/v1/reconcile", post(reconcile))
            .route("/v1/stream", get(upgrade))
            .with_state(self.clone())
            .layer(DefaultBodyLimit::max(128 * 1024))
            .layer(middleware::from_fn_with_state(token, require_token));
        if let Some(tracer) = telemetry::axum_tracer() {
            router.layer(middleware::from_fn(observe_response)).layer(
                middleware::from_fn_with_state(tracer, gotel::tracers::axum::trace),
            )
        } else {
            router
        }
    }

    async fn preview_root_current_async(
        &self,
        root: PathBuf,
        base: Revision,
    ) -> Result<bool, Failure> {
        let published = self.published_revision();
        if base > published {
            return Ok(false);
        }
        let current = self
            .read(move |read| {
                Ok(read.watermark() == published && preview_roots_unchanged(&read, &root, base)?)
            })
            .await?;
        Ok(current && self.published_revision() == published)
    }

    async fn read<T: Send + 'static>(
        &self,
        operation: impl FnOnce(Read) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        let index = self.inner.index.clone();
        let started = telemetry::enabled().then(Instant::now);
        let context = Context::current();
        let permit = self
            .inner
            .readers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Failure::Internal)?;
        if let Some(started) = started {
            READER_WAIT.record(started.elapsed().as_secs_f64(), &[]);
        }
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _attached = context.attach();
            operation(index.read()?)
        })
        .await
        .map_err(|_| Failure::Internal)?
    }
}

async fn observe_response(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
        .to_owned();
    let response = next.run(request).await;
    RESPONSES.add(
        1,
        &[
            KeyValue::new("http.route", route),
            KeyValue::new(
                "http.response.status_code",
                i64::from(response.status().as_u16()),
            ),
        ],
    );
    response
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("selection evidence is incomplete: {0}")]
    SelectionIncomplete(&'static str),
    #[error("candidate scan evidence is unavailable")]
    CandidateEvidenceUnavailable,
    #[error("candidate session is unavailable")]
    MissingCandidateSession,
    #[error("candidate estimate token is unavailable")]
    MissingCandidateEstimate,
    #[error("candidate search token is unavailable")]
    MissingCandidateSearch,
    #[error("candidate rank token is unavailable")]
    MissingCandidateRank,
    #[error("too many candidate sessions")]
    CandidateSessionLimit,
    #[error("type session is unavailable")]
    MissingTypeSession,
    #[error("type rank token is unavailable")]
    MissingTypeRank,
    #[error("selection session is unavailable")]
    MissingSession,
    #[error("too many selection sessions")]
    SessionLimit,
    #[error("too many type sessions")]
    TypeSessionLimit,
    #[error("invalid indexed API request")]
    BadRequest,
    #[error("root is absent from this index")]
    MissingRoot,
    #[error("directory is absent from this indexed root")]
    MissingDirectory,
    #[error("commit chunk is unavailable for this revision and ordinal")]
    MissingCommitChunk,
    #[error("root is outside the configured refresh scope")]
    RefreshScope,
    #[error("forced refresh is busy or unavailable")]
    ForceBusy,
    #[error("forced refresh is unknown or expired")]
    MissingForce,
    #[error("index watermark changed; restart the query")]
    Changed,
    #[error("{0}")]
    SearchInput(&'static str),
    #[error("the first committed scan is pending; retry after the root is indexed")]
    FirstScan,
    #[error("{0}")]
    IndexLimit(String),
    #[error("index read failed")]
    Internal,
}

impl From<index::Error> for Failure {
    fn from(error: index::Error) -> Self {
        match error {
            index::Error::Invalid(_) => Self::BadRequest,
            index::Error::Conflict { .. } => Self::Changed,
            index::Error::LimitExceeded { .. } => Self::IndexLimit(error.to_string()),
            _ => {
                eprintln!("zdirstat API: {error:?}");
                Self::Internal
            }
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::BadRequest => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::SelectionIncomplete(_) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "selection_incomplete")
            }
            Self::MissingSession => (StatusCode::NOT_FOUND, "missing_selection_session"),
            Self::CandidateEvidenceUnavailable => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "candidate_evidence_unavailable",
            ),
            Self::MissingCandidateSession => (StatusCode::NOT_FOUND, "missing_candidate_session"),
            Self::MissingCandidateRank => (StatusCode::NOT_FOUND, "missing_candidate_rank"),
            Self::MissingCandidateSearch => (StatusCode::NOT_FOUND, "missing_candidate_search"),
            Self::MissingCandidateEstimate => (StatusCode::NOT_FOUND, "missing_candidate_estimate"),
            Self::CandidateSessionLimit => {
                (StatusCode::TOO_MANY_REQUESTS, "candidate_sessions_full")
            }
            Self::MissingTypeSession => (StatusCode::NOT_FOUND, "missing_type_session"),
            Self::MissingTypeRank => (StatusCode::NOT_FOUND, "missing_type_rank"),
            Self::SessionLimit => (StatusCode::TOO_MANY_REQUESTS, "selection_sessions_full"),
            Self::TypeSessionLimit => (StatusCode::TOO_MANY_REQUESTS, "type_sessions_full"),
            Self::MissingRoot => (StatusCode::NOT_FOUND, "unknown_root"),
            Self::MissingDirectory => (StatusCode::NOT_FOUND, "unknown_directory"),
            Self::MissingCommitChunk => (StatusCode::NOT_FOUND, "missing_commit_chunk"),
            Self::RefreshScope => (StatusCode::FORBIDDEN, "refresh_scope"),
            Self::ForceBusy => (StatusCode::TOO_MANY_REQUESTS, "force_refresh_busy"),
            Self::MissingForce => (StatusCode::NOT_FOUND, "force_refresh_unknown"),
            Self::Changed => (StatusCode::CONFLICT, "watermark_changed"),
            Self::SearchInput(_) => (StatusCode::BAD_REQUEST, "invalid_query"),
            Self::FirstScan => (StatusCode::SERVICE_UNAVAILABLE, "first_scan"),
            Self::IndexLimit(_) => (StatusCode::UNPROCESSABLE_ENTITY, "index_limit"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "index_read_failed"),
        };
        (
            status,
            Json(serde_json::json!({ "code": code, "message": self.to_string() })),
        )
            .into_response()
    }
}

async fn require_token(
    State(token): State<Option<Token>>,
    request: Request,
    next: Next,
) -> Response {
    // This API is for native clients. Reject browser-origin requests, including
    // cross-site WebSocket upgrades, and DNS rebinding to an unauthenticated listener.
    let headers = request.headers();
    if headers.contains_key(header::ORIGIN)
        || (token.is_none() && !local_host(headers.get(header::HOST)))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if headers
        .get(PATH_FORMAT_HEADER)
        .is_some_and(|format| format.as_bytes() != FORMAT.as_bytes())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "code": "incompatible_paths",
                "message": format!("this index uses {FORMAT} native paths; use a client with the same path encoding")
            })),
        ).into_response();
    }
    if token
        .as_ref()
        .is_some_and(|token| !token.authorizes(request.headers().get(header::AUTHORIZATION)))
    {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(serde_json::json!({ "code": "unauthorized", "message": "valid API bearer token required" })),
        ).into_response();
    }
    let Ok(mut response) = timeout(REQUEST_TIMEOUT, next.run(request)).await else {
        return StatusCode::REQUEST_TIMEOUT.into_response();
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        PATH_FORMAT_HEADER,
        axum::http::HeaderValue::from_static(FORMAT),
    );
    response
}

fn local_host(host: Option<&axum::http::HeaderValue>) -> bool {
    let host = host.and_then(|value| value.to_str().ok());
    let authority = host.and_then(|value| value.parse::<axum::http::uri::Authority>().ok());
    authority.is_some_and(|authority| {
        let host = authority.host();
        let ip = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        host.eq_ignore_ascii_case("localhost")
            || ip
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

async fn status(State(api): State<Api>) -> Result<Json<Status>, Failure> {
    let configured = api.inner.refresh.roots();
    let progress = api
        .inner
        .progress
        .borrow()
        .values()
        .map(|progress| progress.as_ref().clone())
        .collect();
    let status = api
        .read(move |read| {
            let configured: BTreeSet<_> = configured.into_iter().collect();
            let paths: BTreeSet<_> = read
                .roots()?
                .into_iter()
                .chain(configured.iter().cloned())
                .collect();
            let roots = paths
                .into_iter()
                .map(|root| {
                    Ok(RootStatus {
                        configured: Some(configured.contains(&root)),
                        revision: read.root_revision(&root)?,
                        reference_at: read.root_reference(&root)?,
                        root,
                    })
                })
                .collect::<Result<_, index::Error>>()?;
            Ok(Status {
                pid: std::process::id(),
                watermark: read.watermark(),
                roots,
                progress,
            })
        })
        .await?;
    Ok(Json(status))
}

async fn snapshot(
    State(api): State<Api>,
    request: Result<Json<RootRequest>, JsonRejection>,
) -> Result<Response, Failure> {
    let Json(RootRequest { root }) = request.map_err(|_| Failure::BadRequest)?;
    let roots = api.inner.refresh.roots();
    let configured_root = matching_root(&roots, &root)?;
    let configured = configured_root.is_some();
    api.read(move |read| {
        let root = match indexed_root(&read, &root) {
            Ok(root) => root,
            Err(Failure::MissingRoot) if configured => configured_root.unwrap(),
            Err(error) => return Err(error),
        };
        let snapshot = read.snapshot(&root)?;
        let snapshot = match snapshot {
            Some(snapshot) => Some(SnapshotData::from_snapshot(
                snapshot,
                read.completed_scan(&root)?,
                read.completed_subtree_scans(&root)?,
            )),
            None if configured => None,
            None => return Err(Failure::MissingRoot),
        };
        // Release the pinned SQLite read before serializing the response.
        let response = SnapshotResponse {
            watermark: read.watermark(),
            snapshot,
        };
        drop(read);
        let bytes = serde_json::to_vec(&response).map_err(|_| Failure::Internal)?;
        Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
    })
    .await
}

async fn candidate_session_start(
    State(api): State<Api>,
    request: Result<Json<super::CandidateSessionStart>, JsonRejection>,
) -> Result<Json<super::CandidateSession>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let directory = api.inner.index.staging_directory().to_path_buf();
    let watermark = request.watermark;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    let start_permit = api
        .inner
        .candidate_starts
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Failure::Internal)?;
    let stage = api
        .read(move |read| {
            let _start_permit = start_permit;
            if read.watermark() != request.watermark {
                return Err(Failure::Changed);
            }
            let root = indexed_root(&read, &request.root)?;
            match index::candidate_stage::CandidateStage::new(
                &directory,
                &read,
                root,
                request.rules.into(),
                &|| stop.load(Ordering::Relaxed),
            ) {
                Ok(Some(stage)) => Ok(stage),
                Ok(None) => Err(Failure::MissingRoot),
                Err(
                    index::Error::LimitExceeded { .. }
                    | index::Error::Invalid("candidate scan evidence unavailable"),
                ) => Err(Failure::CandidateEvidenceUnavailable),
                Err(error) => Err(error.into()),
            }
        })
        .await?;
    Ok(Json(super::CandidateSession {
        session: api.inner.candidate_sessions.insert(stage, watermark)?,
        watermark,
    }))
}
async fn candidate_session_build(
    State(api): State<Api>,
    request: Result<Json<super::CandidateBuildRequest>, JsonRejection>,
) -> Result<Json<index::candidate_stage::CandidateBuildPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .build(&read, request.step, &|| stop.load(Ordering::Relaxed))
                .map_err(Into::into)
        })
        .await?,
    ))
}
async fn candidate_rank_start(
    State(api): State<Api>,
    request: Result<Json<super::CandidateRankStart>, JsonRejection>,
) -> Result<Json<super::CandidateRankToken>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let (watermark, token) = api
        .read(move |read| {
            let token = stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .rank_start(&read, request.spec)?;
            Ok((read.watermark(), token))
        })
        .await?;
    Ok(Json(super::CandidateRankToken { watermark, token }))
}
async fn candidate_rank(
    State(api): State<Api>,
    request: Result<Json<super::CandidateRankRequest>, JsonRejection>,
) -> Result<Json<index::candidate_stage::CandidateRankPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            if !stage.has_rank(request.token) {
                return Err(Failure::MissingCandidateRank);
            }
            stage
                .rank_step(&read, request.token, request.offset, &|| {
                    stop.load(Ordering::Relaxed)
                })
                .map_err(Into::into)
        })
        .await?,
    ))
}
async fn candidate_lookup(
    State(api): State<Api>,
    request: Result<Json<super::CandidateLookupRequest>, JsonRejection>,
) -> Result<Json<super::CandidateLookup>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let (watermark, rows) = api
        .read(move |read| {
            let rows = stage.lock().map_err(|_| Failure::Internal)?.lookup(
                &read,
                request.entries,
                request.scope,
            )?;
            Ok((read.watermark(), rows))
        })
        .await?;
    Ok(Json(super::CandidateLookup { watermark, rows }))
}
async fn candidate_estimate_start(
    State(api): State<Api>,
    request: Result<Json<super::CandidateEstimateStart>, JsonRejection>,
) -> Result<Json<super::CandidateEstimateToken>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let (watermark, token) = api
        .read(move |read| {
            let token = stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .estimate_start(&read)?;
            Ok((read.watermark(), token))
        })
        .await?;
    Ok(Json(super::CandidateEstimateToken { watermark, token }))
}
async fn candidate_estimate_append(
    State(api): State<Api>,
    request: Result<Json<super::CandidateEstimateAppend>, JsonRejection>,
) -> Result<Json<super::CandidateEstimateOffset>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let (watermark, next) = api
        .read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            if !stage.has_estimate(request.token) {
                return Err(Failure::MissingCandidateEstimate);
            }
            let next =
                stage.estimate_append(&read, request.token, request.offset, request.entries)?;
            Ok((read.watermark(), next))
        })
        .await?;
    Ok(Json(super::CandidateEstimateOffset { watermark, next }))
}
async fn candidate_estimate(
    State(api): State<Api>,
    request: Result<Json<super::CandidateEstimateRequest>, JsonRejection>,
) -> Result<Json<index::candidate_stage::CandidateEstimatePage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            if !stage.has_estimate(request.token) {
                return Err(Failure::MissingCandidateEstimate);
            }
            stage
                .estimate_step(&read, request.token, request.step, &|| {
                    stop.load(Ordering::Relaxed)
                })
                .map_err(Into::into)
        })
        .await?,
    ))
}

fn candidate_search_failure(error: index::candidate_stage::CandidateSearchError) -> Failure {
    match error {
        index::candidate_stage::CandidateSearchError::Index(error) => error.into(),
        index::candidate_stage::CandidateSearchError::Query(report::Error::Invalid(reason)) => {
            Failure::SearchInput(reason)
        }
        index::candidate_stage::CandidateSearchError::Query(report::Error::Unindexed(_)) => {
            Failure::MissingRoot
        }
        index::candidate_stage::CandidateSearchError::Query(
            report::Error::Changed { .. } | report::Error::Restart,
        ) => Failure::Changed,
        index::candidate_stage::CandidateSearchError::Query(_) => Failure::Internal,
    }
}
async fn candidate_search_start(
    State(api): State<Api>,
    request: Result<Json<super::CandidateSearchStart>, JsonRejection>,
) -> Result<Json<super::CandidateSearchToken>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let (watermark, token) = api
        .read(move |read| {
            let token = stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .search_start(&read, request.spec)
                .map_err(candidate_search_failure)?;
            Ok((read.watermark(), token))
        })
        .await?;
    Ok(Json(super::CandidateSearchToken { watermark, token }))
}
async fn candidate_search(
    State(api): State<Api>,
    request: Result<Json<super::CandidateSearchRequest>, JsonRejection>,
) -> Result<Json<index::candidate_stage::CandidateSearchPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.candidate_sessions.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            if !stage.has_search(request.token) {
                return Err(Failure::MissingCandidateSearch);
            }
            stage
                .search_step(&read, request.token, request.offset, &|| {
                    stop.load(Ordering::Relaxed)
                })
                .map_err(candidate_search_failure)
        })
        .await?,
    ))
}

async fn candidate_session_close(
    State(api): State<Api>,
    request: Result<Json<super::CandidateSessionRef>, JsonRejection>,
) -> Result<Json<super::CandidateClosed>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let watermark = api.inner.candidate_sessions.remove(&request.session)?;
    Ok(Json(super::CandidateClosed {
        watermark,
        closed: true,
    }))
}

async fn type_session_start(
    State(api): State<Api>,
    request: Result<Json<super::TypeSessionStart>, JsonRejection>,
) -> Result<Json<super::TypeSession>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let directory = api.inner.index.staging_directory().to_path_buf();
    let watermark = request.watermark;
    let stage = api
        .read(move |read| {
            if read.watermark() != request.watermark {
                return Err(Failure::Changed);
            }
            let root = indexed_root(&read, &request.root)?;
            let browse = read
                .entry(&root, request.browse_id)?
                .filter(|row| row.entry.kind == crate::snapshot::EntryKind::Directory)
                .ok_or(Failure::MissingDirectory)?;
            let reference = read.root_reference(&root)?.ok_or(Failure::MissingRoot)?;
            Ok(index::type_stage::TypeStage::new(
                &directory,
                root,
                browse,
                request.watermark,
                reference,
            )?)
        })
        .await?;
    Ok(Json(super::TypeSession {
        session: api.inner.type_sessions.insert(stage, watermark)?,
        watermark,
    }))
}
async fn type_session_build(
    State(api): State<Api>,
    request: Result<Json<super::TypeBuildRequest>, JsonRejection>,
) -> Result<Json<index::type_stage::TypeBuildPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.type_sessions.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .build(&read, request.after, &|| stop.load(Ordering::Relaxed))
                .map_err(Into::into)
        })
        .await?,
    ))
}
async fn type_rank_start(
    State(api): State<Api>,
    request: Result<Json<super::TypeRankStart>, JsonRejection>,
) -> Result<Json<super::TypeRankToken>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.type_sessions.get(&request.session)?;
    let (watermark, token) = api
        .read(move |read| {
            let token = stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .rank_start(&read, request.spec)?;
            Ok((read.watermark(), token))
        })
        .await?;
    Ok(Json(super::TypeRankToken { watermark, token }))
}
async fn type_rank(
    State(api): State<Api>,
    request: Result<Json<super::TypeRankRequest>, JsonRejection>,
) -> Result<Json<index::type_stage::TypeRankPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.type_sessions.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            if !stage.has_rank(request.token) {
                return Err(Failure::MissingTypeRank);
            }
            stage
                .rank_step(&read, request.token, request.offset, &|| {
                    stop.load(Ordering::Relaxed)
                })
                .map_err(Into::into)
        })
        .await?,
    ))
}
async fn type_lookup(
    State(api): State<Api>,
    request: Result<Json<super::TypeLookupRequest>, JsonRejection>,
) -> Result<Json<super::TypeLookup>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.type_sessions.get(&request.session)?;
    let (watermark, rows) = api
        .read(move |read| {
            let rows = stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .lookup(&read, request.keys)?;
            Ok((read.watermark(), rows))
        })
        .await?;
    Ok(Json(super::TypeLookup { watermark, rows }))
}
async fn type_session_close(
    State(api): State<Api>,
    request: Result<Json<super::TypeSessionRef>, JsonRejection>,
) -> Result<Json<super::TypeClosed>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let watermark = api.inner.type_sessions.remove(&request.session)?;
    Ok(Json(super::TypeClosed {
        watermark,
        closed: true,
    }))
}

async fn selection_start(
    State(api): State<Api>,
    request: Result<Json<super::SelectionStart>, JsonRejection>,
) -> Result<Json<super::SelectionSession>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let directory = api.inner.index.staging_directory().to_path_buf();
    let stage = api
        .read(move |read| {
            if request.watermark != read.watermark() {
                return Err(Failure::Changed);
            }
            let root = indexed_root(&read, &request.root)?;
            Ok(index::selection::SelectionStage::new(
                &directory,
                root,
                request.root_identity,
                request.watermark,
            )?)
        })
        .await?;
    Ok(Json(super::SelectionSession {
        session: api.inner.selections.insert(stage)?,
    }))
}
async fn selection_append(
    State(api): State<Api>,
    request: Result<Json<super::SelectionAppend>, JsonRejection>,
) -> Result<Json<super::SelectionOffset>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if request.marks.is_empty() || request.marks.len() > MAX_QUERY_PAGE as usize {
        return Err(Failure::BadRequest);
    }
    let stage = api.inner.selections.get(&request.session)?;
    let next = api
        .read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            stage.check_revision(&read)?;
            stage.append(request.offset, &request.marks)?;
            Ok(stage.count())
        })
        .await?;
    Ok(Json(super::SelectionOffset { next }))
}
async fn selection_finish(
    State(api): State<Api>,
    request: Result<Json<super::SelectionSession>, JsonRejection>,
) -> Result<Json<index::selection::SelectionResult>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.selections.get(&request.session)?;
    Ok(Json(
        api.read(move |read| {
            stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .resolve(&read)
                .map_err(Into::into)
        })
        .await?,
    ))
}
async fn selection_finish_page(
    State(api): State<Api>,
    request: Result<Json<super::SelectionPageRequest>, JsonRejection>,
) -> Result<Json<index::selection::SelectionFinishPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.selections.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    Ok(Json(
        api.read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            stage
                .resolve_page(&read, request.offset, request.limit, &|| {
                    stop.load(Ordering::Relaxed)
                })
                .map_err(Into::into)
        })
        .await?,
    ))
}

async fn selection_page(
    State(api): State<Api>,
    request: Result<Json<super::SelectionPageRequest>, JsonRejection>,
) -> Result<Json<index::selection::SelectionPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.selections.get(&request.session)?;
    Ok(Json(
        api.read(move |read| {
            stage
                .lock()
                .map_err(|_| Failure::Internal)?
                .page(&read, request.offset, request.limit)
                .map_err(Into::into)
        })
        .await?,
    ))
}
async fn selection_inventory(
    State(api): State<Api>,
    request: Result<Json<super::SelectionInventoryRequest>, JsonRejection>,
) -> Result<Json<index::selection::InventoryPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.selections.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    let result = api
        .read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            Ok(
                stage.inventory_with(&read, request.after, request.limit, &|| {
                    stop.load(Ordering::Relaxed)
                }),
            )
        })
        .await?;
    match result {
        Ok(page) => Ok(Json(page)),
        Err(index::selection::InventoryError::Index(error)) => Err(error.into()),
        Err(index::selection::InventoryError::Incomplete(reason)) => {
            Err(Failure::SelectionIncomplete(reason))
        }
        Err(index::selection::InventoryError::Cancelled) => Err(Failure::BadRequest),
    }
}

async fn selection_measured_inventory(
    State(api): State<Api>,
    request: Result<Json<super::SelectionInventoryRequest>, JsonRejection>,
) -> Result<Json<super::SelectionMeasuredInventory>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.selections.get(&request.session)?;
    let refresh = Arc::clone(&api.inner.refresh);
    let permit = api
        .inner
        .selection_measurements
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Failure::Internal)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    let result = api
        .read(move |read| {
            let _permit = permit;
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            let root_path = stage.root().to_owned();
            if !refresh.roots().contains(&root_path) {
                return Err(Failure::RefreshScope);
            }
            let root = read
                .by_path(&root_path, &root_path)?
                .ok_or(Failure::MissingRoot)?
                .entry;
            let page = match stage.inventory_with(&read, request.after, request.limit, &|| {
                stop.load(Ordering::Relaxed)
            }) {
                Ok(page) => page,
                Err(index::selection::InventoryError::Index(error)) => return Err(error.into()),
                Err(index::selection::InventoryError::Incomplete(reason)) => {
                    return Err(Failure::SelectionIncomplete(reason));
                }
                Err(index::selection::InventoryError::Cancelled) => {
                    return Err(Failure::BadRequest);
                }
            };
            let measurements =
                crate::cleanup::measure_missing_inventory(&root, &page.entries, &|| {
                    stop.load(Ordering::Relaxed)
                })
                .map_err(|_| {
                    Failure::SelectionIncomplete("source filesystem could not be verified")
                })?;
            Ok(super::SelectionMeasuredInventory { page, measurements })
        })
        .await?;
    Ok(Json(result))
}

async fn selection_summary_inventory(
    State(api): State<Api>,
    request: Result<Json<super::SelectionInventoryRequest>, JsonRejection>,
) -> Result<Json<index::selection::InventoryPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let stage = api.inner.selections.get(&request.session)?;
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    let result = api
        .read(move |read| {
            let mut stage = stage.lock().map_err(|_| Failure::Internal)?;
            Ok(
                stage.summary_inventory_with(&read, request.after, request.limit, &|| {
                    stop.load(Ordering::Relaxed)
                }),
            )
        })
        .await?;
    match result {
        Ok(page) => Ok(Json(page)),
        Err(index::selection::InventoryError::Index(error)) => Err(error.into()),
        Err(index::selection::InventoryError::Incomplete(reason)) => {
            Err(Failure::SelectionIncomplete(reason))
        }
        Err(index::selection::InventoryError::Cancelled) => Err(Failure::BadRequest),
    }
}

async fn selection_close(
    State(api): State<Api>,
    request: Result<Json<super::SelectionSession>, JsonRejection>,
) -> Result<Json<bool>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    api.inner.selections.remove(&request.session)?;
    Ok(Json(true))
}

async fn scoped_search(
    State(api): State<Api>,
    request: Result<Json<super::ScopedSearchRequest>, JsonRejection>,
) -> Result<Json<super::ScopedSearchPage>, Failure> {
    let Json(mut request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit) {
        return Err(Failure::BadRequest);
    }
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    let result = api
        .read(move |read| {
            if request.watermark != read.watermark() {
                return Err(Failure::Changed);
            }
            request.root = indexed_root(&read, &request.root)?;
            Ok(super::scoped_search::search(&read, request, &|| {
                stop.load(Ordering::Relaxed)
            }))
        })
        .await?;
    match result {
        Ok(Some(page)) => Ok(Json(page)),
        Ok(None) => Err(Failure::MissingDirectory),
        Err(report::Error::Changed { .. } | report::Error::Restart) => Err(Failure::Changed),
        Err(report::Error::Invalid(reason)) => Err(Failure::SearchInput(reason)),
        Err(report::Error::Unindexed(_)) => Err(Failure::MissingRoot),
        Err(error) => {
            eprintln!("zdirstat API scoped search: {error:?}");
            Err(Failure::Internal)
        }
    }
}

async fn sorted_directory(
    State(api): State<Api>,
    request: Result<Json<super::SortedDirectoryRequest>, JsonRejection>,
) -> Result<Json<super::SortedDirectoryPage>, Failure> {
    let Json(mut request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || (request.after.is_some() && request.before.is_some())
        || (request.last && (request.after.is_some() || request.before.is_some()))
    {
        return Err(Failure::BadRequest);
    }
    Ok(Json(
        api.read(move |read| {
            if request.watermark != read.watermark() {
                return Err(Failure::Changed);
            }
            request.root = indexed_root(&read, &request.root)?;
            super::sorted_directory::sorted_directory(&read, &request)?
                .ok_or(Failure::MissingDirectory)
        })
        .await?,
    ))
}

async fn type_summary(
    State(api): State<Api>,
    request: Result<Json<super::TypeSummaryRequest>, JsonRejection>,
) -> Result<Json<super::TypeSummary>, Failure> {
    let Json(mut request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit) {
        return Err(Failure::BadRequest);
    }
    Ok(Json(
        api.read(move |read| {
            if request.watermark != read.watermark() {
                return Err(Failure::Changed);
            }
            request.root = indexed_root(&read, &request.root)?;
            super::type_summary::summary(&read, &request)?.ok_or(Failure::MissingDirectory)
        })
        .await?,
    ))
}

async fn type_members(
    State(api): State<Api>,
    request: Result<Json<super::TypeMembersRequest>, JsonRejection>,
) -> Result<Json<super::TypeMembers>, Failure> {
    let Json(mut request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || request.keys.is_empty()
        || request.keys.len() > MAX_QUERY_PAGE as usize
    {
        return Err(Failure::BadRequest);
    }
    Ok(Json(
        api.read(move |read| {
            if request.watermark != read.watermark() {
                return Err(Failure::Changed);
            }
            request.root = indexed_root(&read, &request.root)?;
            if let Some(after) = &request.after
                && let Some(canonical) = report::scope_in_root(after, &request.root)
            {
                request.after = Some(canonical);
            }
            super::type_summary::members(&read, &request)?.ok_or(Failure::MissingDirectory)
        })
        .await?,
    ))
}

async fn scan_preview_page(
    State(api): State<Api>,
    request: Result<Json<super::ScanPreviewPageRequest>, JsonRejection>,
) -> Result<Json<super::ScanPreviewPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let descriptor = request.preview;
    if descriptor.instance != api.inner.force_instance {
        return Err(Failure::Changed);
    }
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || (request.after.is_some() && request.before.is_some())
    {
        return Err(Failure::BadRequest);
    }
    let local = api
        .inner
        .preview_pages
        .get(
            descriptor.producer,
            &descriptor.root,
            descriptor.generation,
            descriptor.epoch,
            descriptor.base,
            descriptor.revision,
        )
        .is_some();
    if !local {
        let is_current = || {
            api.inner
                .preview
                .borrow()
                .as_ref()
                .and_then(|frame| frame.paged.as_ref())
                == Some(&descriptor)
        };
        if !is_current()
            || !api
                .preview_root_current_async(descriptor.root.clone(), descriptor.base)
                .await?
        {
            return Err(Failure::Changed);
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let forwarded = super::ScanPreviewPageRequest {
            preview: descriptor.clone(),
            directory: request.directory,
            after: request.after,
            before: request.before,
            limit: request.limit,
        };
        if !api.inner.refresh.preview_page(forwarded, sender) {
            return Err(Failure::Changed);
        }
        let page = tokio::time::timeout(Duration::from_secs(10), receiver)
            .await
            .map_err(|_| Failure::Changed)?
            .map_err(|_| Failure::Changed)?
            .map_err(|_| Failure::Changed)?;
        if page.preview != descriptor
            || page.page.watermark != descriptor.revision
            || !is_current()
            || !api
                .preview_root_current_async(descriptor.root.clone(), descriptor.base)
                .await?
        {
            return Err(Failure::Changed);
        }
        return Ok(Json(page));
    }
    let query = crate::index::preview::PreviewPageRequest {
        producer: descriptor.producer,
        root: descriptor.root.clone(),
        generation: descriptor.generation,
        epoch: descriptor.epoch,
        base: descriptor.base,
        revision: descriptor.revision,
        directory: request.directory,
        after: request.after,
        before: request.before,
        limit: request.limit,
    };
    let registry = api.inner.preview_pages.clone();
    let worker_registry = registry.clone();
    let committed_index = api.inner.index.clone();
    let base = descriptor.base;
    let published = api.published_revision();
    let root = descriptor.root.clone();
    if base > published {
        return Err(Failure::Changed);
    }
    let permit = api
        .inner
        .readers
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Failure::Internal)?;
    let page = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let current = || -> io::Result<bool> {
            let read = committed_index.read().map_err(io::Error::other)?;
            Ok(read.watermark() == published
                && preview_roots_unchanged(&read, &root, base).map_err(io::Error::other)?)
        };
        if !current()? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "committed index changed",
            ));
        }
        let page = worker_registry.page(&query)?;
        if !current()? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "committed index changed",
            ));
        }
        Ok(page)
    })
    .await
    .map_err(|_| Failure::Internal)?
    .map_err(|error| match error.kind() {
        io::ErrorKind::WouldBlock => Failure::Changed,
        io::ErrorKind::InvalidInput => Failure::BadRequest,
        io::ErrorKind::NotFound => Failure::MissingDirectory,
        _ => Failure::Internal,
    })?;
    if !api
        .preview_root_current_async(descriptor.root.clone(), base)
        .await?
        || registry
            .get(
                descriptor.producer,
                &descriptor.root,
                descriptor.generation,
                descriptor.epoch,
                descriptor.base,
                descriptor.revision,
            )
            .is_none()
    {
        return Err(Failure::Changed);
    }
    Ok(Json(super::ScanPreviewPage {
        preview: descriptor,
        page: page.page,
        ancestors: page.ancestors,
    }))
}

async fn directory_page(
    State(api): State<Api>,
    request: Result<Json<super::DirectoryRequest>, JsonRejection>,
) -> Result<Json<super::DirectoryPage>, Failure> {
    let Json(mut request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || (request.after.is_some() && request.before.is_some())
    {
        return Err(Failure::BadRequest);
    }
    let page = api
        .read(move |read| {
            let watermark = read.watermark();
            if request
                .watermark
                .is_some_and(|expected| expected != watermark)
            {
                return Err(Failure::Changed);
            }
            request.root = indexed_root(&read, &request.root)?;
            let reference_at = read
                .root_reference(&request.root)?
                .ok_or(Failure::MissingRoot)?;
            let directory = match request.directory {
                Some(id) => read.entry(&request.root, id)?,
                None => read.by_path(&request.root, &request.root)?,
            }
            .filter(|indexed| indexed.entry.kind == crate::snapshot::EntryKind::Directory)
            .ok_or(Failure::MissingDirectory)?;
            let mut children = if let Some(before) = request.before {
                read.children_before(&request.root, directory.entry.id, before, request.limit + 1)?
            } else {
                read.children_after(
                    &request.root,
                    directory.entry.id,
                    request.after,
                    request.limit + 1,
                )?
            };
            let overflow = children.len() > request.limit as usize;
            if overflow {
                children.pop();
            }
            if request.before.is_some() {
                children.reverse();
            }
            let next = (request.before.is_some() || overflow)
                .then(|| children.last().map(|child| child.entry.id))
                .flatten();
            let previous = (request.after.is_some() || (request.before.is_some() && overflow))
                .then(|| children.first().map(|child| child.entry.id))
                .flatten();
            Ok(super::DirectoryPage {
                watermark,
                reference_at,
                directory,
                children,
                next,
                previous,
            })
        })
        .await?;
    Ok(Json(page))
}

async fn commit_chunk(
    State(api): State<Api>,
    request: Result<Json<super::CommitChunkRequest>, JsonRejection>,
) -> Result<Json<super::CommitChunk>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let chunk = api
        .read(move |read| {
            let (encoded_bytes, data) = read
                .commit_chunk(request.revision, request.ordinal)?
                .ok_or(Failure::MissingCommitChunk)?;
            Ok(super::CommitChunk {
                revision: request.revision,
                ordinal: request.ordinal,
                encoded_bytes,
                data,
            })
        })
        .await?;
    Ok(Json(chunk))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SemanticToken {
    version: u8,
    revision: Revision,
    ordinal: u64,
    cursor: index::SemanticCursor,
}

fn semantic_mac(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    let mut inner = [0x36; 64];
    let mut outer = [0x5c; 64];
    for (position, byte) in key.iter().enumerate() {
        inner[position] ^= byte;
        outer[position] ^= byte;
    }
    let mut hash = Sha256::new();
    hash.update(inner);
    hash.update(data);
    let digest = hash.finalize();
    let mut hash = Sha256::new();
    hash.update(outer);
    hash.update(digest);
    hash.finalize().into()
}

fn encode_semantic_token(key: &[u8; 32], token: &SemanticToken) -> Result<String, Failure> {
    let mut data = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .serialize(token)
        .map_err(|_| Failure::Internal)?;
    data.extend_from_slice(&semantic_mac(key, &data));
    Ok(hex::encode(data))
}

fn decode_semantic_token(
    key: &[u8; 32],
    text: &str,
    revision: Revision,
    version: u8,
) -> Result<SemanticToken, Failure> {
    if text.len() > 4096 {
        return Err(Failure::BadRequest);
    }
    let bytes = hex::decode(text).map_err(|_| Failure::BadRequest)?;
    let split = bytes.len().checked_sub(32).ok_or(Failure::BadRequest)?;
    let (data, supplied) = bytes.split_at(split);
    let expected = semantic_mac(key, data);
    if supplied
        .iter()
        .zip(expected)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        != 0
    {
        return Err(Failure::BadRequest);
    }
    let token: SemanticToken = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(data.len() as u64)
        .reject_trailing_bytes()
        .deserialize(data)
        .map_err(|_| Failure::BadRequest)?;
    if token.version != version || token.revision != revision {
        return Err(Failure::BadRequest);
    }
    Ok(token)
}

async fn semantic_replay(
    State(api): State<Api>,
    request: Result<Json<super::SemanticReplayRequest>, JsonRejection>,
) -> Result<Json<super::SemanticReplayPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    semantic_replay_version(api, request, 1).await
}

async fn semantic_replay_v2(
    State(api): State<Api>,
    request: Result<Json<super::SemanticReplayRequest>, JsonRejection>,
) -> Result<Json<super::SemanticReplayPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    semantic_replay_version(api, request, 2).await
}

async fn semantic_replay_version(
    api: Api,
    request: super::SemanticReplayRequest,
    version: u8,
) -> Result<Json<super::SemanticReplayPage>, Failure> {
    let key = api.inner.semantic_key;
    let mut token = match request.cursor {
        Some(cursor) => decode_semantic_token(&key, &cursor, request.revision, version)?,
        None => SemanticToken {
            version,
            revision: request.revision,
            ordinal: 0,
            cursor: Default::default(),
        },
    };
    if token.ordinal != request.ordinal {
        return Err(Failure::BadRequest);
    }
    let ordinal = token.ordinal;
    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));
    let (cursor, events, complete) = api
        .read(move |read| {
            const MAX_PAGE_BYTES: usize = 1024 * 1024 - 16 * 1024;
            const MAX_STEPS: usize = 512;
            const MAX_PROGRESS_STEPS: usize = 16;
            let mut events = Vec::new();
            let decoder = read.semantic_decoder(token.revision)?.ok_or(Failure::MissingCommitChunk)?;
            let mut bytes = 0;
            let mut complete = false;
            let mut progress_steps = 0;
            for _ in 0..MAX_STEPS {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(Failure::BadRequest);
                }
                let mut candidate = token.cursor.clone();
                let event = decoder.step(&mut candidate, 512, version == 2).map_err(|error| match error {
                    index::Error::Encoding(ref encoded) if matches!(encoded.as_ref(), bincode::ErrorKind::Io(error) if error.kind() == io::ErrorKind::NotFound) => Failure::MissingCommitChunk,
                    other => Failure::from(other),
                })?;
                let Some(event) = event else {
                    token.cursor = candidate;
                    progress_steps += 1;
                    if progress_steps >= MAX_PROGRESS_STEPS {
                        break;
                    }
                    continue;
                };
                let encoded = serde_json::to_vec(&event).map_err(|_| Failure::Internal)?;
                if encoded.len() > MAX_PAGE_BYTES {
                    return Err(Failure::IndexLimit(
                        "semantic replay event exceeds page size".into(),
                    ));
                }
                if bytes + encoded.len() > MAX_PAGE_BYTES {
                    break;
                }
                bytes += encoded.len();
                complete = matches!(event, index::SemanticEvent::End);
                events.push(event);
                token.cursor = candidate;
                if complete {
                    break;
                }
            }
            Ok((token.cursor, events, complete))
        })
        .await?;
    let next = if complete {
        None
    } else {
        Some(encode_semantic_token(
            &key,
            &SemanticToken {
                version,
                revision: request.revision,
                ordinal: ordinal.checked_add(1).ok_or(Failure::BadRequest)?,
                cursor,
            },
        )?)
    };
    Ok(Json(super::SemanticReplayPage {
        revision: request.revision,
        ordinal,
        events,
        next,
    }))
}

async fn query(
    State(api): State<Api>,
    request: Result<Json<QueryRequest>, JsonRejection>,
) -> Result<Json<QueryResult>, Failure> {
    let Json(QueryRequest {
        root,
        watermark,
        query,
    }) = request.map_err(|_| Failure::BadRequest)?;
    let result = api
        .read(move |read| {
            if watermark.is_some_and(|value| value != read.watermark()) {
                return Err(Failure::Changed);
            }
            let root = indexed_root(&read, &root)?;
            if read.root_revision(&root)? == Revision(0) {
                return Err(Failure::MissingRoot);
            }
            execute_query(&read, &root, query)
        })
        .await?;
    Ok(Json(result))
}

async fn index_report(
    State(api): State<Api>,
    request: Result<Json<super::IndexReportRequest>, JsonRejection>,
) -> Result<Json<super::IndexReport>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let result = api
        .read(move |read| {
            let root = indexed_root(&read, &request.root)?;
            if request.revision == Revision(0) || read.root_revision(&root)? != request.revision {
                return Err(Failure::Changed);
            }
            let (times, issues) = read.snapshot_report(&root)?.ok_or(Failure::MissingRoot)?;
            Ok(super::IndexReport {
                watermark: read.watermark(),
                times,
                issues,
            })
        })
        .await?;
    Ok(Json(result))
}

async fn root_query(
    State(api): State<Api>,
    request: Result<Json<super::RootQueryRequest>, JsonRejection>,
) -> Result<Json<QueryResult>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let result = api
        .read(move |read| {
            let root = indexed_root(&read, &request.root)?;
            if request.revision == Revision(0) || read.root_revision(&root)? != request.revision {
                return Err(Failure::Changed);
            }
            execute_query(&read, &root, request.query)
        })
        .await?;
    Ok(Json(result))
}

fn execute_query(
    read: &Read,
    root: &std::path::Path,
    query: Query,
) -> Result<QueryResult, Failure> {
    let mut next = None;
    let entries = match query {
        Query::Entry { id } => read.entry(root, id)?.into_iter().collect(),
        Query::ByPath { path } => {
            let path = report::scope_in_root(&path, root).unwrap_or(path);
            read.by_path(root, &path)?.into_iter().collect()
        }
        Query::Ancestry { id } => read.ancestry(root, id)?,
        Query::Page {
            after,
            limit,
            filter,
        } => {
            if !(1..=MAX_QUERY_PAGE).contains(&limit) {
                return Err(Failure::BadRequest);
            }
            let mut entries = match filter {
                PageFilter::All => read.entries_after(root, after, limit + 1)?,
                PageFilter::Children { directory } => {
                    read.children_after(root, directory, after, limit + 1)?
                }
                PageFilter::NoExtension => {
                    read.entries_by_extension(root, None, after, limit + 1)?
                }
                PageFilter::Extension { suffix } => {
                    read.entries_by_extension(root, Some(suffix.as_os_str()), after, limit + 1)?
                }
            };
            if entries.len() > limit as usize {
                entries.pop();
                next = entries.last().map(|entry| entry.entry.id);
            }
            entries
        }
    };
    Ok(QueryResult {
        watermark: read.watermark(),
        entries,
        next,
    })
}

struct CancelSearch(Arc<AtomicBool>);

impl Drop for CancelSearch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn search(
    State(api): State<Api>,
    request: Result<Json<SearchRequest>, JsonRejection>,
) -> Result<Json<report::Page>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let mut roots = api.inner.refresh.roots();
    if let Some(scope) = &request.query.scope {
        roots = roots
            .into_iter()
            .filter(|root| report::scope_in_root(scope, root).is_some())
            .max_by_key(|root| root.components().count())
            .into_iter()
            .collect();
    }
    let configured = roots.clone();
    let scoped = request.query.scope.is_some();
    let catch_up = request.catch_up && request.cursor.is_none();
    let cancelled = CancelSearch(Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&cancelled.0);
    #[cfg(test)]
    let probe = api.inner.search_probe.lock().unwrap().take();
    let (page, first_scan) = api
        .read(move |read| {
            #[cfg(test)]
            if let Some(probe) = probe {
                probe.hold_until_cancelled(&stop);
            }
            let page = report::page(
                &read,
                &request.query,
                request.limit,
                request.cursor.as_deref(),
                &|| stop.load(Ordering::Relaxed),
            );
            let first_scan = !configured.is_empty()
                && configured.iter().try_fold(true, |pending, root| {
                    read.root_revision(root)
                        .map(|revision| pending && revision == Revision(0))
                })?;
            let first_scan = if first_scan
                && let (Some(scope), Some(owner)) = (&request.query.scope, configured.first())
            {
                // An uncommitted configured root owns its scope ahead of a
                // less-specific committed root.
                !read.roots()?.into_iter().any(|root| {
                    root.components().count() >= owner.components().count()
                        && report::scope_in_root(scope, &root).is_some()
                })
            } else {
                first_scan
            };
            Ok((page, first_scan))
        })
        .await?;
    if catch_up && matches!(page, Ok(_) | Err(report::Error::Unindexed(_))) {
        for root in roots {
            request_refresh(&api, root);
        }
    }
    if first_scan && matches!(&page, Ok(page) if scoped || page.revision == Revision(0)) {
        return Err(Failure::FirstScan);
    }
    match page {
        Ok(page) => Ok(Json(page)),
        Err(report::Error::Changed { .. } | report::Error::Restart) => Err(Failure::Changed),
        Err(report::Error::Invalid(reason)) => Err(Failure::SearchInput(reason)),
        Err(report::Error::Unindexed(_)) if first_scan => Err(Failure::FirstScan),
        Err(report::Error::Unindexed(_)) => Err(Failure::MissingRoot),
        Err(report::Error::Source(error))
            if matches!(
                error.downcast_ref::<index::Error>(),
                Some(index::Error::LimitExceeded { .. })
            ) =>
        {
            Err(Failure::IndexLimit(error.to_string()))
        }
        Err(error) => {
            eprintln!("zdirstat API search: {error:?}");
            Err(Failure::Internal)
        }
    }
}

async fn refresh(
    State(api): State<Api>,
    request: Result<Json<RootRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<RefreshReply>), Failure> {
    let Json(RootRequest { root }) = request.map_err(|_| Failure::BadRequest)?;
    let root = matching_root(&api.inner.refresh.roots(), &root)?.ok_or(Failure::RefreshScope)?;
    let reply = request_refresh(&api, root);
    let code = match reply {
        RefreshReply::Queued | RefreshReply::AlreadyPending => StatusCode::ACCEPTED,
        RefreshReply::Fresh => StatusCode::OK,
        RefreshReply::Busy => StatusCode::TOO_MANY_REQUESTS,
    };
    Ok((code, Json(reply)))
}

async fn force_refresh(
    State(api): State<Api>,
    request: Result<Json<RootRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ForceRefreshTicket>), Failure> {
    let Json(RootRequest { root }) = request.map_err(|_| Failure::BadRequest)?;
    let root = matching_root(&api.inner.refresh.roots(), &root)?.ok_or(Failure::RefreshScope)?;
    let (completion, completed) = tokio::sync::oneshot::channel();
    let generation = {
        let mut requests = api.inner.forced.lock().unwrap();
        if requests.len() >= MAX_FORCED_REFRESHES {
            let oldest_completed = requests.iter().find_map(|(generation, status)| {
                (!matches!(&status.state, ForceRefreshState::Pending)).then_some(*generation)
            });
            if let Some(oldest) = oldest_completed {
                requests.remove(&oldest);
            } else {
                return Err(Failure::ForceBusy);
            }
        }
        let generation = api
            .inner
            .refresh
            .force(&root, completion)
            .ok_or(Failure::ForceBusy)?;
        requests.insert(
            generation,
            ForceRefreshStatus {
                root,
                generation,
                instance: api.inner.force_instance.clone(),
                state: ForceRefreshState::Pending,
            },
        );
        generation
    };
    let worker = api.clone();
    tokio::spawn(async move {
        let state = match completed.await {
            Ok(Ok(())) => match worker.read(|read| Ok(read.watermark())).await {
                Ok(watermark) => ForceRefreshState::Complete { watermark },
                Err(_) => ForceRefreshState::Failed {
                    message: "could not read the completed index revision".into(),
                },
            },
            Ok(Err(message)) => ForceRefreshState::Failed { message },
            Err(_) => ForceRefreshState::Failed {
                message: "refresh worker stopped before completion".into(),
            },
        };
        if let Some(status) = worker.inner.forced.lock().unwrap().get_mut(&generation) {
            status.state = state;
        }
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(ForceRefreshTicket {
            generation,
            instance: api.inner.force_instance.clone(),
        }),
    ))
}

async fn force_refresh_status(
    State(api): State<Api>,
    request: Result<Json<ForceRefreshTicket>, JsonRejection>,
) -> Result<Json<ForceRefreshStatus>, Failure> {
    let Json(ForceRefreshTicket {
        generation,
        instance,
    }) = request.map_err(|_| Failure::BadRequest)?;
    if instance != api.inner.force_instance {
        return Err(Failure::MissingForce);
    }
    api.inner
        .forced
        .lock()
        .unwrap()
        .get(&generation)
        .cloned()
        .map(Json)
        .ok_or(Failure::MissingForce)
}

async fn reconcile(
    State(api): State<Api>,
    request: Result<Json<ReconcileRequest>, JsonRejection>,
) -> Result<Json<ReconcileReply>, Failure> {
    let Json(ReconcileRequest { root, path }) = request.map_err(|_| Failure::BadRequest)?;
    // Leave time for the response to pass through the common API deadline.
    #[cfg(not(test))]
    let wait = RECONCILE_WAIT;
    #[cfg(test)]
    let wait = api.inner.reconcile_wait;
    if !api.inner.refresh.roots().contains(&root)
        || path
            .as_ref()
            .is_some_and(|path| !super::mutation_path_in_scope(&root, path))
    {
        return Err(Failure::RefreshScope);
    }
    let (completion, completed) = tokio::sync::oneshot::channel();
    let accepted = match path {
        Some(path) => api.inner.refresh.reconcile_path(&root, &path, completion),
        None => api.inner.refresh.reconcile(&root, completion),
    };
    if !accepted {
        return Ok(Json(ReconcileReply::Busy));
    }
    let reply = match tokio::time::timeout(wait, completed).await {
        Ok(Ok(Ok(()))) => ReconcileReply::Complete,
        Ok(Ok(Err(error))) => ReconcileReply::Failed(error),
        Ok(Err(_)) => ReconcileReply::Failed("refresh worker dropped the request".into()),
        Err(_) => ReconcileReply::StillRunning,
    };
    Ok(Json(reply))
}

// Resolve only equivalent spellings already present in the pinned index. Do
// not use filesystem canonicalization here: it can cross a link or a mount
// and would turn an API spelling convenience into broader access to a root.
fn indexed_root(read: &Read, requested: &std::path::Path) -> Result<PathBuf, Failure> {
    let roots = read.roots()?;
    if let Some(exact) = roots.iter().find(|root| root.as_path() == requested) {
        return Ok(exact.clone());
    }
    let mut equivalent = roots
        .iter()
        .filter(|root| dunce::simplified(root) == dunce::simplified(requested));
    let root = equivalent.next().ok_or(Failure::MissingRoot)?;
    if equivalent.next().is_some() {
        return Err(Failure::BadRequest);
    }
    Ok(root.clone())
}

fn matching_root(
    roots: &[PathBuf],
    requested: &std::path::Path,
) -> Result<Option<PathBuf>, Failure> {
    if let Some(exact) = roots.iter().find(|root| root.as_path() == requested) {
        return Ok(Some(exact.clone()));
    }
    let mut matches = roots
        .iter()
        .filter(|root| dunce::simplified(root) == dunce::simplified(requested));
    let first = matches.next().cloned();
    if matches.next().is_some() {
        return Err(Failure::BadRequest);
    }
    Ok(first)
}

fn request_refresh(api: &Api, root: PathBuf) -> RefreshReply {
    let prior = api.inner.progress.borrow().get(&root).cloned();
    let reply = api.inner.refresh.request(&root);
    if reply == RefreshReply::Queued {
        api.inner.progress.send_if_modified(|roots| {
            let unchanged = match (prior.as_ref(), roots.get(&root)) {
                (None, None) => true,
                (Some(prior), Some(current)) => Arc::ptr_eq(prior, current),
                _ => false,
            };
            if unchanged {
                roots.insert(
                    root.clone(),
                    Arc::new(Progress {
                        root,
                        phase: RefreshPhase::Queued,
                        observed: 0,
                        issues: 0,
                        message: None,
                    }),
                );
            }
            unchanged
        });
    }
    reply
}

#[derive(Deserialize)]
struct Resume {
    after: u64,
    #[serde(default)]
    semantic: bool,
    #[serde(default)]
    preview: bool,
}

async fn upgrade(
    State(api): State<Api>,
    Parameters(Resume {
        after,
        semantic,
        preview,
    }): Parameters<Resume>,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(permit) = api.inner.streams.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let parent = Context::current();
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .max_write_buffer_size(MAX_STREAM_MESSAGE + 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _client = STREAM_CLIENTS.enter();
            let operation = telemetry::operation_with_parent("stream.session", &parent);
            let result = stream(socket, api, Revision(after), semantic, preview)
                .with_context(operation.context().clone())
                .await;
            if let Err(error) = &result {
                // A failed peer write or close is recoverable via the durable journal.
                if matches!(error, StreamError::Read(_)) {
                    eprintln!("zdirstat API stream: {error}");
                }
                if matches!(error, StreamError::Transport) {
                    STREAM_DISCONNECTS.add(1, &[KeyValue::new("stream.reason", "transport")]);
                }
            }
            operation.finish_result(&result);
        })
}

#[derive(Debug, thiserror::Error)]
enum StreamError {
    #[error(transparent)]
    Read(#[from] Failure),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
    #[error("stream closed or peer write timed out")]
    Transport,
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<(), StreamError> {
    timeout(WRITE_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| StreamError::Transport)?
        .map_err(|_| StreamError::Transport)
}

async fn event(socket: &mut WebSocket, event: StreamEvent) -> Result<(), StreamError> {
    send(socket, Message::Text(serde_json::to_string(&event)?.into())).await
}

async fn resnapshot(
    socket: &mut WebSocket,
    watermark: Revision,
    reason: Gap,
) -> Result<(), StreamError> {
    let reason_label = match reason {
        Gap::Ahead => "ahead",
        Gap::Missing => "missing",
        Gap::ReplayLimit => "replay_limit",
        Gap::OversizedCommit => "oversized_commit",
    };
    let attributes = [KeyValue::new("stream.reason", reason_label)];
    let operation = telemetry::operation_with_attributes("stream.resnapshot", &attributes);
    let result = async {
        event(socket, StreamEvent::Resnapshot { watermark, reason }).await?;
        STREAM_GAPS.add(1, &attributes);
        send(socket, Message::Close(None)).await
    }
    .with_context(operation.context().clone())
    .await;
    operation.finish_result(&result);
    result
}

/// Internal slots are bounded by the existing stream permit count. The gauge
/// exports only the maximum across clients and contains no client identity.
struct LagSlot<'a> {
    slots: &'a Mutex<[Option<(u64, u64)>; MAX_CLIENTS]>,
    index: usize,
}

impl<'a> LagSlot<'a> {
    fn new(slots: &'a Mutex<[Option<(u64, u64)>; MAX_CLIENTS]>) -> Option<Self> {
        if !telemetry::enabled() {
            return None;
        }
        let mut states = slots.lock().unwrap();
        let index = states
            .iter()
            .position(Option::is_none)
            .expect("each stream lag slot is reserved under a stream permit");
        states[index] = Some((0, 0));
        Some(Self { slots, index })
    }

    fn record(&self, state: Option<(u64, u64)>) {
        let mut states = self.slots.lock().unwrap();
        states[self.index] = state;
        let (replay, ack) = states.iter().flatten().fold((0, 0), |current, lag| {
            (current.0.max(lag.0), current.1.max(lag.1))
        });
        CURRENT_LAG.record(replay, &[KeyValue::new("stream.stage", "replay")]);
        CURRENT_LAG.record(ack, &[KeyValue::new("stream.stage", "ack")]);
    }
}

impl Drop for LagSlot<'_> {
    fn drop(&mut self) {
        self.record(None);
    }
}

struct CommitFrame(Vec<u8>);

impl Write for CommitFrame {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_STREAM_MESSAGE - self.0.len() {
            return Err(io::Error::other(
                "commit exceeds the WebSocket message limit",
            ));
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_commit_frame(
    read: Read,
    cursor: Revision,
) -> Result<(Revision, Result<String, Gap>), Failure> {
    let watermark = read.watermark();
    let expected = Revision(cursor.0 + 1);
    let Some(size) = read.commit_size(expected)? else {
        return Ok((watermark, Err(Gap::Missing)));
    };
    if size > MAX_STREAM_MESSAGE as i64 {
        return Ok((watermark, Err(Gap::OversizedCommit)));
    }
    let Some(commit) = read
        .commits_after(cursor, 1)?
        .pop()
        .filter(|commit| commit.revision == expected)
    else {
        return Ok((watermark, Err(Gap::Missing)));
    };
    drop(read);
    let mut message = CommitFrame(Vec::new());
    match serde_json::to_writer(&mut message, &StreamEvent::Commit { commit }) {
        Ok(()) => {
            let json = String::from_utf8(message.0).map_err(|_| Failure::Internal)?;
            Ok((watermark, Ok(json)))
        }
        Err(error) if error.is_io() => Ok((watermark, Err(Gap::OversizedCommit))),
        Err(_) => Err(Failure::Internal),
    }
}

async fn stream(
    mut socket: WebSocket,
    api: Api,
    mut cursor: Revision,
    semantic: bool,
    wants_preview: bool,
) -> Result<(), StreamError> {
    let lag = LagSlot::new(&api.inner.stream_lags);
    let mut published = api.inner.published.subscribe();
    let mut progress = api.inner.progress.subscribe();
    let mut preview = api.inner.preview.subscribe();
    let mut shutdown = api.inner.shutdown.subscribe();
    let watermark = api.read(|read| Ok(read.watermark())).await?;
    if cursor > watermark {
        return resnapshot(&mut socket, watermark, Gap::Ahead).await;
    }
    event(&mut socket, StreamEvent::Ready { watermark }).await?;
    let mut next_commit = Instant::now();
    let mut next_progress = Instant::now();
    let mut pending_progress = true;
    let mut next_preview = Instant::now();
    let mut pending_preview = true;
    let mut ping = Instant::now() + HEARTBEAT;
    let mut awaiting_pong = false;
    let mut unacked = VecDeque::<(Revision, usize, Instant, bool, Option<u64>)>::new();
    let mut unacked_bytes = 0;
    let mut last_ack = cursor;
    let mut last_lag = None;

    loop {
        let available = *published.borrow_and_update();
        if let Some(lag) = &lag {
            let current = Some((available.0.saturating_sub(cursor.0), cursor.0 - last_ack.0));
            if current != last_lag {
                lag.record(current);
                last_lag = current;
            }
        }
        if *shutdown.borrow() {
            return send(&mut socket, Message::Close(None)).await;
        }
        if available.0.saturating_sub(cursor.0) > REPLAY_LIMIT {
            return resnapshot(&mut socket, available, Gap::ReplayLimit).await;
        }
        let ack_deadline = unacked.front().map(|&(_, _, deadline, _, _)| deadline);
        tokio::select! {
            _ = shutdown.changed() => {}
            _ = published.changed() => {}
            _ = progress.changed() => { pending_progress = true; }
            _ = preview.changed(), if wants_preview => { pending_preview = true; }
            _ = sleep_until(next_commit), if cursor < available && unacked.len() < MAX_UNACKED && unacked_bytes < UNACKED_BYTES_THRESHOLD && (!semantic || unacked.is_empty()) => {
                STREAM_LAG.record(available.0 - cursor.0, &[KeyValue::new("stream.stage", "replay")]);
                let (watermark, frame) = api.read(move |read| read_commit_frame(read, cursor)).await?;
                let (json, paged) = match frame {
                    Ok(json) => (json, false),
                    Err(Gap::OversizedCommit) if semantic => {
                        let revision = Revision(cursor.0 + 1);
                        if !api.read(move |read| Ok(read.commit_chunk(revision, 0)?.is_some())).await? {
                            return resnapshot(&mut socket, watermark, Gap::OversizedCommit).await;
                        }
                        (serde_json::to_string(&StreamEvent::CommitPaged { revision }).map_err(|_| StreamError::Transport)?, true)
                    },
                    Err(reason) => return resnapshot(&mut socket, watermark, reason).await,
                };
                let size = json.len();
                send(&mut socket, Message::Text(json.into())).await?;
                let delivery = [KeyValue::new("stream.message", "commit")];
                STREAM_DELIVERIES.add(1, &delivery);
                STREAM_BYTES.record(size as u64, &delivery);
                cursor.0 += 1;
                unacked_bytes += size;
                let deadline = if paged { PAGED_ACK_TIMEOUT } else { ACK_TIMEOUT };
                unacked.push_back((cursor, size, Instant::now() + deadline, paged, None));
                next_commit = Instant::now() + MIN_BATCH_INTERVAL;
            }
            _ = sleep_until(next_progress), if pending_progress => {
                let roots = progress.borrow_and_update().values().map(|progress| progress.as_ref().clone()).collect();
                event(&mut socket, StreamEvent::Progress { roots }).await?;
                STREAM_DELIVERIES.add(1, &[KeyValue::new("stream.message", "progress")]);
                pending_progress = false;
                next_progress = Instant::now() + MIN_BATCH_INTERVAL;
            }
            _ = sleep_until(next_preview), if pending_preview && wants_preview => {
                let frame = preview.borrow_and_update().clone();
                if let Some(frame) = frame {
                    send(&mut socket, Message::Text(frame.json.clone().into())).await?;
                }
                pending_preview = false;
                next_preview = Instant::now() + Duration::from_millis(500);
            }
            _ = sleep_until(ping), if !unacked.iter().any(|(_, _, _, paged, _)| *paged) => {
                if awaiting_pong {
                    return Err(StreamError::Transport);
                }
                send(&mut socket, Message::Ping(Default::default())).await?;
                if let Some(lag) = &lag {
                    lag.record(last_lag);
                }
                awaiting_pong = true;
                ping = Instant::now() + HEARTBEAT;
            }
            _ = sleep_until(ack_deadline.unwrap_or(ping)), if ack_deadline.is_some() => {
                STREAM_DISCONNECTS.add(1, &[KeyValue::new("stream.reason", "ack_timeout")]);
                telemetry::event(Severity::Warn, "stream acknowledgement timeout", &[]);
                return send(&mut socket, Message::Close(None)).await;
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(progress) = serde_json::from_str::<super::StreamReplayProgress>(text.as_str()) {
                        let Some((revision, _, deadline, true, last)) = unacked.front_mut() else {
                            return send(&mut socket, Message::Close(None)).await;
                        };
                        if !semantic || *revision != progress.progress || last.is_some_and(|previous| progress.ordinal <= previous) {
                            return send(&mut socket, Message::Close(None)).await;
                        }
                        *last = Some(progress.ordinal);
                        *deadline = Instant::now() + PAGED_ACK_TIMEOUT;
                        awaiting_pong = false;
                        ping = Instant::now() + HEARTBEAT;
                        continue;
                    }
                    let Ok(StreamAck { ack }) = serde_json::from_str(text.as_str()) else {
                        return send(&mut socket, Message::Close(None)).await;
                    };
                    if ack > cursor {
                        return send(&mut socket, Message::Close(None)).await;
                    }
                    last_ack = last_ack.max(ack);
                    while unacked.front().is_some_and(|&(revision, _, _, _, _)| revision <= ack) {
                        let (_, bytes, deadline, paged, _) = unacked.pop_front().expect("an acknowledged revision");
                        if !paged {
                            STREAM_ACK_DELAY.record(
                                ACK_TIMEOUT.saturating_sub(deadline.saturating_duration_since(Instant::now())).as_secs_f64(),
                                &[],
                            );
                        }
                        unacked_bytes -= bytes;
                    }
                    STREAM_LAG.record(cursor.0 - ack.0, &[KeyValue::new("stream.stage", "ack")]);
                }
                Some(Ok(Message::Pong(_))) => awaiting_pong = false,
                Some(Ok(Message::Ping(data))) => {
                    send(&mut socket, Message::Pong(data)).await?;
                }
                Some(Ok(Message::Close(_))) => return Ok(()),
                Some(Err(_)) | None => {
                    STREAM_DISCONNECTS.add(1, &[KeyValue::new("stream.reason", "peer_lost")]);
                    telemetry::event(Severity::Warn, "stream peer lost", &[]);
                    return Ok(());
                }
                Some(Ok(_)) => return send(&mut socket, Message::Close(None)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, thread};
    use tokio::sync::{Notify, oneshot};

    pub(super) struct SearchProbe {
        started: Arc<Notify>,
        result: oneshot::Sender<bool>,
    }

    impl SearchProbe {
        pub(super) fn hold_until_cancelled(self, stop: &AtomicBool) {
            self.started.notify_one();
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = self.result.send(stop.load(Ordering::Relaxed));
        }
    }

    struct NoRoots;
    impl Refresh for NoRoots {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn request(&self, _: &Path) -> RefreshReply {
            unreachable!("no configured roots")
        }
    }

    #[test]
    fn preview_fence_tracks_its_root_across_other_root_commits() {
        let fixture = tempfile::tempdir().unwrap();
        let first = fixture.path().join("first");
        let second = fixture.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(first.join("file"), b"one").unwrap();
        std::fs::write(second.join("file"), b"two").unwrap();
        let first = dunce::canonicalize(first).unwrap();
        let second = dunce::canonicalize(second).unwrap();
        let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let scan = |root: &Path| {
            index
                .scan(root, |_| std::ops::ControlFlow::Continue(()))
                .unwrap()
        };
        let first_commit = index.commit(&[scan(&first)]).unwrap().unwrap();
        let base = first_commit.revision;
        api.publish(&[first_commit]).unwrap();
        assert!(api.preview_root_current(&first, base).unwrap());
        let other = index.commit(&[scan(&second)]).unwrap().unwrap();
        assert!(!api.preview_root_current(&first, base).unwrap());
        api.publish(&[other]).unwrap();
        assert!(api.preview_root_current(&first, base).unwrap());
        let nested = first.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let nested_commit = index.commit(&[scan(&nested)]).unwrap().unwrap();
        let nested_base = nested_commit.revision;
        api.publish(&[nested_commit]).unwrap();
        assert!(!api.preview_root_current(&first, base).unwrap());
        assert!(api.preview_root_current(&nested, nested_base).unwrap());
        std::fs::write(first.join("file"), b"new").unwrap();
        let same = index.commit(&[scan(&first)]).unwrap().unwrap();
        api.publish(&[same]).unwrap();
        assert!(!api.preview_root_current(&first, base).unwrap());
        assert!(!api.preview_root_current(&nested, nested_base).unwrap());
    }

    #[tokio::test]
    async fn paged_scan_preview_serves_bounded_fenced_pages() {
        use crate::scan::ScanEvent;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let mut scan = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        for path in [&root, &root.join("file")] {
            let (observation, _) = crate::scan::observe_file(path).unwrap();
            scan.accept(ScanEvent::Observed(&observation)).unwrap();
        }
        let producer = api.begin_preview_producer().unwrap();
        let descriptor = api
            .register_paged_preview(producer, scan.publish(1, 0, Revision(0)).unwrap().unwrap())
            .unwrap();
        let request = super::super::ScanPreviewPageRequest {
            preview: descriptor.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 1,
        };
        let local = crate::api::Client::in_process(api.clone());
        let page = local.scan_preview_page(&request).await.unwrap();
        assert_eq!(page.preview, descriptor);
        assert_eq!(page.page.children.len(), 1);
        assert_eq!(page.page.children[0].entry.path, root.join("file"));
        assert_eq!(page.ancestors.len(), 1);

        let listener = crate::api::ListenerConfig {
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
        let remote = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(listener.serve(async {
            let _ = stop.await;
        }));
        assert_eq!(
            remote
                .scan_preview_page(&request)
                .await
                .unwrap()
                .page
                .children
                .len(),
            1
        );
        let mut stale_instance = request.clone();
        stale_instance.preview.instance.push('0');
        assert!(
            remote
                .scan_preview_page(&stale_instance)
                .await
                .unwrap_err()
                .watermark_changed()
        );

        // A different root may commit during this scan. Its revision must not
        // suppress the still-current preview, even after the global watermark moves.
        let other = temp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("other-file"), b"other").unwrap();
        let other = dunce::canonicalize(other).unwrap();
        let update = index
            .scan(&other, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let other_commit = index.commit(&[update]).unwrap().unwrap();
        api.publish(&[other_commit]).unwrap();
        assert_eq!(
            remote
                .scan_preview_page(&request)
                .await
                .unwrap()
                .page
                .children
                .len(),
            1
        );
        let next = scan.publish(1, 0, Revision(0)).unwrap().unwrap();
        api.register_paged_preview(producer, next).unwrap();

        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        // The database has advanced, even though the stream publication has not.
        assert!(
            remote
                .scan_preview_page(&request)
                .await
                .unwrap_err()
                .watermark_changed()
        );
        let _ = shutdown.send(());
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn remote_preview_page_is_fenced_by_bridge_and_committed_revision() {
        struct Root(std::path::PathBuf);
        impl crate::api::bridge::IndexerControl for Root {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn refresh(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(&self, _: &Path, _: super::super::ReconcileCompletion) -> Option<u64> {
                None
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let (proxy, commands) = crate::api::bridge::proxy::channel(vec![root.clone()]);
        let api = Api::new(index.clone(), proxy).unwrap();
        let (publisher, receiver) = crate::api::bridge::PreviewPublisher::channel();
        let (client_stream, indexer_stream) = tokio::io::duplex(65536);
        let indexer = tokio::spawn(crate::api::bridge::serve_indexer(
            indexer_stream,
            Arc::new(Root(root.clone())),
            "a".repeat(32),
            receiver,
        ));
        let receiver_api = api.clone();
        let actor = tokio::spawn(crate::api::bridge::proxy::run(
            client_stream,
            commands,
            move |event| {
                if let StreamEvent::Preview {
                    paged: Some(descriptor),
                    ..
                } = event
                {
                    receiver_api.remote_paged_preview(descriptor).unwrap();
                }
            },
        ));
        let mut scan = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        for path in [&root, &root.join("file")] {
            let (observation, _) = crate::scan::observe_file(path).unwrap();
            scan.accept(crate::scan::ScanEvent::Observed(&observation))
                .unwrap();
        }
        publisher.publish(crate::daemon::Preview::Paged(
            scan.publish(7, 0, Revision(0)).unwrap().unwrap(),
        ));
        let descriptor = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(descriptor) = api
                    .inner
                    .preview
                    .borrow()
                    .as_ref()
                    .and_then(|frame| frame.paged.clone())
                {
                    break descriptor;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let request = super::super::ScanPreviewPageRequest {
            preview: descriptor,
            directory: None,
            after: None,
            before: None,
            limit: 1,
        };
        let client = crate::api::Client::in_process(api.clone());
        let page = client.scan_preview_page(&request).await.unwrap();
        assert_eq!(page.page.children[0].entry.path, root.join("file"));
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        assert!(
            client
                .scan_preview_page(&request)
                .await
                .unwrap_err()
                .watermark_changed()
        );
        actor.abort();
        indexer.abort();
        let _ = actor.await;
        let _ = indexer.await;
    }

    #[tokio::test]
    async fn rejected_paged_update_retires_current_epoch() {
        use crate::scan::ScanEvent;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let mut scan = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let (observation, _) = crate::scan::observe_file(&root).unwrap();
        scan.accept(ScanEvent::Observed(&observation)).unwrap();
        let first = scan.publish(1, 0, Revision(0)).unwrap().unwrap();
        api.preview(crate::daemon::Preview::Paged(first.clone()));
        assert!(api.inner.preview.borrow().as_ref().unwrap().paged.is_some());

        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        api.preview(crate::daemon::Preview::Paged(first));
        let frame = api.inner.preview.borrow().clone().unwrap();
        assert!(frame.failed);
        assert!(frame.paged.is_none());
        assert!(frame.json.contains("Live scan preview is unavailable"));
    }

    #[tokio::test]
    async fn in_process_client_supports_requests_and_streams() {
        use crate::snapshot::LocalSnapshotProvider;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        client.status().await.unwrap();
        let mut stream = client.subscribe_preview(Revision(0)).await.unwrap();
        api.preview(crate::daemon::Preview::Snapshot {
            generation: 1,
            base: Revision(0),
            root,
            snapshot,
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    stream.recv().await.unwrap(),
                    StreamEvent::Preview { generation: 1, .. }
                ) {
                    break;
                }
            }
        })
        .await
        .expect("in-process stream should deliver a preview");
        api.stop();
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.recv().await.is_ok() {}
        })
        .await
        .expect("in-process stream should stop before the index is removed");
    }

    #[test]
    fn preview_reset_is_generation_fenced_and_does_not_commit() {
        use crate::snapshot::LocalSnapshotProvider;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        api.preview(crate::daemon::Preview::Snapshot {
            generation: 2,
            base: Revision(0),
            root: root.clone(),
            snapshot,
        });
        api.preview(crate::daemon::Preview::Clear { generation: 1 });
        let frame = api.inner.preview.borrow().clone().unwrap();
        assert!(matches!(
            serde_json::from_str::<StreamEvent>(&frame.json).unwrap(),
            StreamEvent::Preview {
                generation: 2,
                snapshot: Some(_),
                ..
            }
        ));
        api.preview(crate::daemon::Preview::Clear { generation: 2 });
        let frame = api.inner.preview.borrow().clone().unwrap();
        assert!(matches!(
            serde_json::from_str::<StreamEvent>(&frame.json).unwrap(),
            StreamEvent::Preview {
                generation: 2,
                snapshot: None,
                ..
            }
        ));
        assert_eq!(index.read().unwrap().watermark(), Revision(0));
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_none());
    }

    struct HeldReconciliation {
        root: PathBuf,
        completion: std::sync::Mutex<Option<crate::api::ReconcileCompletion>>,
    }

    struct HeldForcedRefreshes {
        root: PathBuf,
        next: std::sync::atomic::AtomicU64,
        completions: std::sync::Mutex<Vec<crate::api::ReconcileCompletion>>,
    }

    impl Refresh for HeldForcedRefreshes {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
        fn force(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> Option<u64> {
            assert_eq!(root, self.root);
            self.completions.lock().unwrap().push(completion);
            Some(self.next.fetch_add(1, Ordering::Relaxed))
        }
    }

    #[tokio::test]
    async fn forced_refresh_registry_preserves_pending_and_evicts_completed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let refresh = Arc::new(HeldForcedRefreshes {
            root: root.clone(),
            next: std::sync::atomic::AtomicU64::new(1),
            completions: std::sync::Mutex::new(Vec::new()),
        });
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, refresh.clone()).unwrap();
        for expected in 1..=MAX_FORCED_REFRESHES as u64 {
            let (_, Json(ticket)) = force_refresh(
                State(api.clone()),
                Ok(Json(RootRequest { root: root.clone() })),
            )
            .await
            .unwrap();
            assert_eq!(ticket.generation, expected);
        }
        assert!(matches!(
            force_refresh(
                State(api.clone()),
                Ok(Json(RootRequest { root: root.clone() }))
            )
            .await,
            Err(Failure::ForceBusy)
        ));
        refresh
            .completions
            .lock()
            .unwrap()
            .remove(0)
            .send(Ok(()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    api.inner
                        .forced
                        .lock()
                        .unwrap()
                        .get(&1)
                        .map(|status| &status.state),
                    Some(ForceRefreshState::Complete { .. })
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (_, Json(ticket)) = force_refresh(State(api.clone()), Ok(Json(RootRequest { root })))
            .await
            .unwrap();
        assert_eq!(ticket.generation, MAX_FORCED_REFRESHES as u64 + 1);
        assert!(!api.inner.forced.lock().unwrap().contains_key(&1));
        assert_eq!(api.inner.forced.lock().unwrap().len(), MAX_FORCED_REFRESHES);
    }

    impl Refresh for HeldReconciliation {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }

        fn request(&self, _: &Path) -> RefreshReply {
            panic!("reconciliation must not call the cached refresh route")
        }

        fn reconcile(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> bool {
            assert_eq!(root, self.root);
            assert!(
                self.completion
                    .lock()
                    .unwrap()
                    .replace(completion)
                    .is_none()
            );
            true
        }
    }

    #[tokio::test]
    async fn reconciliation_returns_structured_pending_before_the_http_deadline() {
        use crate::api::{Client, Error, ListenerConfig};

        let temp = tempfile::tempdir().unwrap();
        let refresh = Arc::new(HeldReconciliation {
            root: temp.path().to_owned(),
            completion: std::sync::Mutex::default(),
        });
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let mut api = Api::new(index, refresh.clone()).unwrap();
        Arc::get_mut(&mut api.inner).unwrap().reconcile_wait = Duration::ZERO;
        let listener = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api)
        .await
        .unwrap();
        let address = listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let (stop, shutdown) = oneshot::channel();
        let server = tokio::spawn(listener.serve(async {
            let _ = shutdown.await;
        }));

        let result = timeout(
            Duration::from_secs(3),
            client.reconcile_after_mutation(&refresh.root),
        )
        .await
        .expect("short wait returned a structured response");
        assert!(
            matches!(result, Err(Error::ReconcileStillRunning)),
            "{result:?}"
        );
        assert!(refresh.completion.lock().unwrap().is_some());
        assert!(client.status().await.is_ok());
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn disconnected_ranked_request_releases_the_only_reader() {
        use crate::{
            api::{Client, ListenerConfig},
            snapshot::ByteMetric,
        };
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let _held = api.inner.readers.acquire_many(15).await.unwrap();
        let started = Arc::new(Notify::new());
        let (result, cancelled) = oneshot::channel();
        *api.inner.search_probe.lock().unwrap() = Some(SearchProbe {
            started: started.clone(),
            result,
        });
        let listener = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let addr = listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let client = Client::new(&format!("http://{addr}"), None, None).unwrap();
        let (stop, shutdown) = oneshot::channel();
        let server = tokio::spawn(listener.serve(async {
            let _ = shutdown.await;
        }));
        let req = SearchRequest {
            query: report::Query {
                view: report::View::List,
                text: "".into(),
                scope: None,
                metric: ByteMetric::Allocated,
                filters: report::Filters::default(),
            },
            limit: 1,
            cursor: None,
            catch_up: false,
        };
        let pending = tokio::spawn({
            let client = client.clone();
            let req = req.clone();
            async move { client.search(&req).await }
        });
        timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        assert_eq!(api.inner.readers.available_permits(), 0);
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let quick = timeout(Duration::from_secs(3), client.search(&req))
            .await
            .expect("first query kept the only reader")
            .unwrap();
        assert!(quick.hits.is_empty());
        assert!(
            cancelled.await.unwrap(),
            "slow scan reached its uncancelled deadline"
        );
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}
