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
    CachedViewOutcome, CachedViewRequest, CachedViewResponse, ForceRefreshState,
    ForceRefreshStatus, ForceRefreshTicket, Gap, IngestRequest, IngestResponse, MAX_QUERY_PAGE,
    PATH_FORMAT_HEADER, PageFilter, Progress, Query, QueryRequest, QueryResult, ReconcileReply,
    ReconcileRequest, Refresh, RefreshPhase, RefreshReply, RootRequest, RootStatus, SearchRequest,
    SnapshotData, SnapshotResponse, SnapshotSync, Status, StreamAck, StreamEvent,
    codec::path::FORMAT, listener::Token,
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
const MAX_PREVIEW_ROOTS: usize = 256;
const WALK_FALLBACK_STATUS: &str = "Backend: walk; direct MFT unavailable";
const MAX_PREVIEW_BYTES: usize = 64 * 1024 * 1024;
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
    direct: Mutex<BTreeMap<PathBuf, DirectBackend>>,
    backend_owners: Mutex<BackendOwners>,
    direct_restarts: Mutex<BTreeMap<String, super::direct::mft::DirectRestartStatus>>,
    refresh: Arc<dyn Refresh>,
    published: watch::Sender<Revision>,
    progress: watch::Sender<BTreeMap<PathBuf, Arc<Progress>>>,
    preview: watch::Sender<BTreeMap<PathBuf, Arc<PreviewFrame>>>,
    preview_pages: crate::index::preview::PreviewRegistry,
    forced: Mutex<BTreeMap<u64, ForceRefreshStatus>>,
    force_instance: String,
    stream_instance: String,
    shutdown: watch::Sender<bool>,
    streams: Arc<Semaphore>,
    stream_lags: Mutex<[Option<(u64, u64)>; MAX_CLIENTS]>,
    readers: Arc<Semaphore>,
    selections: super::selection::Sessions,
    selection_measurements: Arc<Semaphore>,
    type_sessions: super::type_sessions::Sessions,
    candidate_sessions: super::candidate_sessions::Sessions,
    candidate_starts: Arc<Semaphore>,
    freshness_sessions: super::freshness_session::FreshnessSessions,
    freshness_steps: Arc<Semaphore>,
    semantic_key: [u8; 32],
    #[cfg(test)]
    reconcile_wait: Duration,
    #[cfg(test)]
    search_probe: std::sync::Mutex<Option<tests::SearchProbe>>,
}

#[derive(Clone)]
struct DirectBackend {
    instance: String,
    sender: super::direct::mft::DirectRequestSender,
    live: Arc<Mutex<Option<super::direct::live::DirectLiveHub>>>,
    restarter: Option<Arc<dyn super::direct::supervisor::RestartSource>>,
    reservation: Arc<Mutex<Option<DirectStreamReservation>>>,
    background: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
struct BackendOwners {
    next: u64,
    roots: BTreeMap<PathBuf, BackendOwner>,
}

#[derive(Clone, Copy)]
struct BackendOwner {
    generation: u64,
    walk_fallback: bool,
    managed: bool,
}

/// Ownership of a managed root's backend-selection attempt.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct ManagedBackendToken {
    root: PathBuf,
    generation: u64,
}

/// An obsolete selection cannot publish or admit another backend.
#[doc(hidden)]
#[derive(Debug)]
pub struct StaleManagedBackend;

impl std::fmt::Display for StaleManagedBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("managed backend ownership changed")
    }
}

impl std::error::Error for StaleManagedBackend {}

struct DirectStreamReservation {
    ticket: String,
    bridge: bool,
    /// None while the replacement is starting.
    instance: Option<String>,
    expires: Option<Instant>,
}

/// An indexer-side reservation held while a bridge restart is in flight.
/// Dropping it before readiness releases only this request's reservation.
#[doc(hidden)]
pub struct BridgeDirectReservation {
    api: WeakApi,
    root: PathBuf,
    token: String,
    reservation: Arc<Mutex<Option<DirectStreamReservation>>>,
    ready: bool,
}

impl BridgeDirectReservation {
    pub fn mark_ready(&mut self, instance: &str) -> io::Result<()> {
        let api = self.api.upgrade().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT service stopped")
        })?;
        let roots = api
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let backend = roots
            .get(&self.root)
            .filter(|backend| {
                backend.instance == instance && Arc::ptr_eq(&backend.reservation, &self.reservation)
            })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "direct MFT replacement changed")
            })?;
        let mut reservation = backend
            .reservation
            .lock()
            .map_err(|_| io::Error::other("direct MFT reservation unavailable"))?;
        let pending = reservation
            .as_mut()
            .filter(|pending| {
                pending.bridge && pending.ticket == self.token && pending.instance.is_none()
            })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "direct MFT reservation changed")
            })?;
        pending.instance = Some(instance.to_owned());
        pending.expires = Some(Instant::now() + DIRECT_RESERVATION_TIME);
        self.ready = true;
        Ok(())
    }
}

impl Drop for BridgeDirectReservation {
    fn drop(&mut self) {
        if self.ready {
            return;
        }
        if let Ok(mut reservation) = self.reservation.lock()
            && reservation.as_ref().is_some_and(|pending| {
                pending.bridge && pending.ticket == self.token && pending.instance.is_none()
            })
        {
            *reservation = None;
        }
    }
}

const DIRECT_RESERVATION_TIME: Duration = Duration::from_secs(30);

fn expire_direct_reservation(reservation: &mut Option<DirectStreamReservation>, now: Instant) {
    if reservation
        .as_ref()
        .and_then(|value| value.expires)
        .is_some_and(|expires| expires <= now)
    {
        *reservation = None;
    }
}

fn direct_instance() -> io::Result<String> {
    let mut instance = [0u8; 16];
    super::listener::tls_provider()
        .secure_random
        .fill(&mut instance)
        .map_err(|_| io::Error::other("could not initialize direct MFT instance"))?;
    Ok(hex::encode(instance))
}

struct PreviewFrame {
    generation: u64,
    base: Revision,
    root: PathBuf,
    json: String,
    failed: bool,
    terminal: bool,
    epoch: Option<u64>,
    descriptor: Option<super::PreviewDescriptor>,
}

#[derive(Debug, thiserror::Error)]
#[error("index publication must follow committed revisions in order")]
pub struct PublishError;

impl Api {
    pub(super) fn downgrade(&self) -> WeakApi {
        WeakApi(Arc::downgrade(&self.inner))
    }

    pub fn new(index: Index, refresh: Arc<dyn Refresh>) -> Result<Self, index::Error> {
        let watermark = index.read()?.watermark();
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
        let stream_instance = direct_instance()
            .map_err(|_| index::Error::Invalid("could not initialize stream instance"))?;
        Ok(Self {
            inner: Arc::new(Shared {
                index,
                direct: Mutex::new(BTreeMap::new()),
                backend_owners: Mutex::new(BackendOwners::default()),
                direct_restarts: Mutex::new(BTreeMap::new()),
                refresh,
                published: watch::channel(watermark).0,
                progress: watch::channel(BTreeMap::new()).0,
                preview: watch::channel(BTreeMap::new()).0,
                preview_pages: crate::index::preview::PreviewRegistry::default(),
                forced: Mutex::new(BTreeMap::new()),
                force_instance: hex::encode(force_instance),
                stream_instance,
                shutdown: watch::channel(false).0,
                streams: Arc::new(Semaphore::new(MAX_CLIENTS)),
                stream_lags: Mutex::new([None; MAX_CLIENTS]),
                readers: Arc::new(Semaphore::new(16)),
                selections: super::selection::Sessions::default(),
                selection_measurements: Arc::new(Semaphore::new(1)),
                type_sessions: super::type_sessions::Sessions::default(),
                candidate_sessions: super::candidate_sessions::Sessions::default(),
                candidate_starts: Arc::new(Semaphore::new(2)),
                freshness_sessions: super::freshness_session::FreshnessSessions::default(),
                freshness_steps: Arc::new(Semaphore::new(4)),
                semantic_key,
                #[cfg(test)]
                reconcile_wait: RECONCILE_WAIT,
                #[cfg(test)]
                search_probe: std::sync::Mutex::default(),
            }),
        })
    }

    /// Register one already-verified direct-MFT worker for its configured root.
    /// Each registration gets a fresh instance ID so old client IDs and
    /// continuations cannot silently refer to a replacement worker.
    pub fn attach_direct(
        &self,
        root: PathBuf,
        sender: super::direct::mft::DirectRequestSender,
    ) -> io::Result<String> {
        self.attach_direct_owned(root, sender, None)
    }

    /// Attach only while this managed selection still owns the root.
    #[doc(hidden)]
    pub fn attach_managed_direct(
        &self,
        root: PathBuf,
        sender: super::direct::mft::DirectRequestSender,
        token: &ManagedBackendToken,
    ) -> io::Result<String> {
        self.attach_direct_owned(root, sender, Some(token))
    }

    fn attach_direct_owned(
        &self,
        root: PathBuf,
        sender: super::direct::mft::DirectRequestSender,
        token: Option<&ManagedBackendToken>,
    ) -> io::Result<String> {
        if !root.is_absolute()
            || root.as_os_str().len() > super::direct::mft::MAX_DIRECT_ROOT_BYTES
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct MFT root must be absolute and within the size limit",
            ));
        }
        let instance = direct_instance()?;
        let key = dunce::simplified(&root).to_owned();
        let mut owners = self
            .inner
            .backend_owners
            .lock()
            .map_err(|_| io::Error::other("managed backend ownership unavailable"))?;
        if let Some(token) = token {
            if token.root != key
                || !owners.roots.get(&key).is_some_and(|owner| {
                    owner.generation == token.generation && !owner.walk_fallback
                })
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "managed backend ownership changed",
                ));
            }
        } else if owners
            .roots
            .get(&key)
            .is_some_and(|owner| owner.walk_fallback)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "walk backend must be retired before direct attachment",
            ));
        }
        let mut roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        if roots
            .keys()
            .any(|existing| dunce::simplified(existing) == key)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "direct MFT root already registered",
            ));
        }
        if roots.len() >= super::direct::mft::MAX_DIRECT_ROOTS {
            return Err(io::Error::other("direct MFT root limit reached"));
        }
        if token.is_none() {
            let generation = owners
                .next
                .checked_add(1)
                .ok_or_else(|| io::Error::other("managed backend generation exhausted"))?;
            owners.next = generation;
            owners.roots.insert(
                key.clone(),
                BackendOwner {
                    generation,
                    walk_fallback: false,
                    managed: false,
                },
            );
        }
        roots.insert(
            root.clone(),
            DirectBackend {
                instance: instance.clone(),
                sender,
                live: Arc::new(Mutex::new(None)),
                restarter: None,
                reservation: Arc::new(Mutex::new(None)),
                background: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        drop(roots);
        self.clear_walk_fallback_status(&root);
        Ok(instance)
    }

    /// Snapshot the source registry for an authenticated local indexer bridge.
    #[doc(hidden)]
    pub fn bridge_direct_roots(&self) -> io::Result<Vec<super::bridge::DirectAnnouncement>> {
        let roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        Ok(roots
            .iter()
            .map(|(root, backend)| super::bridge::DirectAnnouncement {
                root: root.clone(),
                instance: backend.instance.clone(),
                startup: backend.sender.startup_status(),
            })
            .collect())
    }

    /// Borrow the current source without transferring its worker ownership.
    #[doc(hidden)]
    pub fn bridge_direct_source(
        &self,
        root: &std::path::Path,
    ) -> Option<super::bridge::DirectSource> {
        let roots = self.inner.direct.lock().ok()?;
        let backend = roots.get(root)?;
        Some(super::bridge::DirectSource {
            instance: backend.instance.clone(),
            sender: backend.sender.clone(),
        })
    }

    /// Subscribe to an indexer-owned traversal only for its exact generation.
    #[doc(hidden)]
    pub fn bridge_direct_feed(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> io::Result<Option<super::bridge::DirectFeed>> {
        let roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let Some(backend) = roots
            .get(root)
            .filter(|backend| backend.instance == instance)
        else {
            return Ok(None);
        };
        let mut reservation = backend
            .reservation
            .lock()
            .map_err(|_| io::Error::other("direct MFT reservation unavailable"))?;
        expire_direct_reservation(&mut reservation, Instant::now());
        let mut live = backend
            .live
            .lock()
            .map_err(|_| io::Error::other("direct MFT live state unavailable"))?;
        if let Some(pending) = reservation.as_ref() {
            if !pending.bridge || pending.instance.as_deref() != Some(instance) || live.is_some() {
                return Ok(None);
            }
            let identity = Arc::new(());
            let observer = direct_live_observer(
                self.clone(),
                root.to_owned(),
                instance.to_owned(),
                identity.clone(),
            );
            let (mut hub, first, start) = super::direct::live::DirectLiveHub::start_paused_observed(
                backend.sender.clone(),
                identity,
                Some(observer),
            );
            let (_, terminal) = hub.subscribe();
            // Keep the traversal active after a bridge disconnect; the lease
            // still fences this particular subscriber.
            let (background, _) = hub.subscribe();
            hub.keep_background_receiver(background);
            *live = Some(hub);
            *reservation = None;
            start
                .send(())
                .map_err(|_| io::Error::other("direct MFT traversal did not start"))?;
            return Ok(Some(super::bridge::DirectFeed::new(first, terminal)));
        }
        let Some(hub) = live.as_ref().filter(|hub| !hub.is_terminal()) else {
            return Ok(None);
        };
        let (events, terminal) = hub.subscribe();
        Ok(Some(super::bridge::DirectFeed::new(events, terminal)))
    }

    /// Reserve a replacement generation before admitting a bridge restart.
    #[doc(hidden)]
    pub fn reserve_bridge_direct(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> io::Result<BridgeDirectReservation> {
        let token = direct_instance()?;
        let roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let backend = roots
            .get(root)
            .filter(|backend| backend.instance == instance)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "direct MFT generation changed")
            })?;
        let reservation = backend.reservation.clone();
        {
            let mut pending = reservation
                .lock()
                .map_err(|_| io::Error::other("direct MFT reservation unavailable"))?;
            expire_direct_reservation(&mut pending, Instant::now());
            if pending.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "direct MFT reservation is busy",
                ));
            }
            *pending = Some(DirectStreamReservation {
                ticket: token.clone(),
                bridge: true,
                instance: None,
                expires: None,
            });
        }
        Ok(BridgeDirectReservation {
            api: self.downgrade(),
            root: root.to_owned(),
            token,
            reservation,
            ready: false,
        })
    }

    /// Admit a restart only for the currently registered source generation.
    #[doc(hidden)]
    pub fn bridge_restart_direct(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
        let roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let backend = roots
            .get(root)
            .filter(|backend| backend.instance == instance)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "direct MFT generation changed")
            })?;
        backend
            .restarter
            .as_ref()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "direct MFT restart unavailable")
            })?
            .try_restart(instance)
    }

    /// Stop a failed or obsolete worker before registering a fresh generation.
    pub fn detach_direct(&self, root: &std::path::Path) -> io::Result<bool> {
        let key = dunce::simplified(root).to_owned();
        let mut owners = self
            .inner
            .backend_owners
            .lock()
            .map_err(|_| io::Error::other("managed backend ownership unavailable"))?;
        let removed = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?
            .remove(root);
        if let Some(backend) = removed {
            owners.roots.remove(&key);
            backend.sender.shutdown();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Replace only the generation owned by the caller. A concurrent owner
    /// cannot be removed or overwritten by an obsolete supervisor.
    pub(crate) fn replace_direct(
        &self,
        root: &std::path::Path,
        expected: &str,
        sender: super::direct::mft::DirectRequestSender,
    ) -> io::Result<String> {
        let instance = direct_instance()?;
        if instance == expected {
            return Err(io::Error::other("direct MFT instance collision"));
        }
        let mut roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let entry = roots
            .get_mut(root)
            .filter(|entry| entry.instance == expected)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "direct MFT generation was replaced",
                )
            })?;
        let restarter = entry.restarter.clone();
        let reservation = entry.reservation.clone();
        let background = entry.background.clone();
        {
            let mut pending = reservation
                .lock()
                .map_err(|_| io::Error::other("direct MFT reservation unavailable"))?;
            // A second replacement invalidates a ready but unclaimed ticket.
            if pending
                .as_ref()
                .is_some_and(|pending| pending.instance.as_deref() == Some(expected))
            {
                *pending = None;
            }
        }
        let old = std::mem::replace(
            entry,
            DirectBackend {
                instance: instance.clone(),
                sender,
                live: Arc::new(Mutex::new(None)),
                restarter,
                reservation,
                background,
            },
        );
        drop(roots);
        old.sender.shutdown();
        Ok(instance)
    }

    pub fn detach_direct_instance(
        &self,
        root: &std::path::Path,
        expected: &str,
    ) -> io::Result<bool> {
        let key = dunce::simplified(root).to_owned();
        let mut owners = self
            .inner
            .backend_owners
            .lock()
            .map_err(|_| io::Error::other("managed backend ownership unavailable"))?;
        let mut roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let removed = if roots
            .get(root)
            .is_some_and(|entry| entry.instance == expected)
        {
            roots.remove(root)
        } else {
            None
        };
        drop(roots);
        if let Some(backend) = removed {
            if owners.roots.get(&key).is_some_and(|owner| !owner.managed) {
                owners.roots.remove(&key);
            }
            backend.sender.shutdown();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn bind_direct_restarter(
        &self,
        root: &std::path::Path,
        instance: &str,
        restarter: Arc<dyn super::direct::supervisor::RestartSource>,
    ) -> io::Result<()> {
        let mut roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let backend = roots
            .get_mut(root)
            .filter(|backend| backend.instance == instance)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "direct MFT generation was replaced",
                )
            })?;
        backend.restarter = Some(restarter);
        Ok(())
    }

    pub(crate) fn owns_direct(
        &self,
        root: &std::path::Path,
        instance: &str,
        sender: &super::direct::mft::DirectRequestSender,
    ) -> bool {
        self.inner.direct.lock().is_ok_and(|roots| {
            roots
                .get(root)
                .is_some_and(|entry| entry.instance == instance && entry.sender.same_worker(sender))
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

    /// Reserve ownership before scheduling a managed classification task.
    #[doc(hidden)]
    pub fn begin_managed_classification(
        &self,
        root: &std::path::Path,
    ) -> io::Result<ManagedBackendToken> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid managed root",
            ));
        }
        let key = dunce::simplified(root).to_owned();
        let mut owners = self
            .inner
            .backend_owners
            .lock()
            .map_err(|_| io::Error::other("managed backend ownership unavailable"))?;
        if owners
            .roots
            .get(&key)
            .is_some_and(|owner| owner.walk_fallback)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "walk backend must be retired before reclassification",
            ));
        }
        let direct = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        if direct.keys().any(|path| dunce::simplified(path) == key) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "direct backend is already registered",
            ));
        }
        let generation = owners
            .next
            .checked_add(1)
            .ok_or_else(|| io::Error::other("managed backend generation exhausted"))?;
        owners.next = generation;
        owners.roots.insert(
            key.clone(),
            BackendOwner {
                generation,
                walk_fallback: false,
                managed: true,
            },
        );
        Ok(ManagedBackendToken {
            root: key,
            generation,
        })
    }

    /// Admit a walk only if the selection still owns this root. The closure
    /// runs under the ownership lock, serializing admission with attachment.
    #[doc(hidden)]
    pub fn admit_managed_walk(
        &self,
        token: &ManagedBackendToken,
        root: &std::path::Path,
        admit: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<bool> {
        if dunce::simplified(root) != token.root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "managed backend root changed",
            ));
        }
        let status_root = matching_root(&self.inner.refresh.roots(), root)
            .map_err(|_| io::Error::other("ambiguous configured root"))?
            .unwrap_or_else(|| root.to_owned());
        let mut owners = self
            .inner
            .backend_owners
            .lock()
            .map_err(|_| io::Error::other("managed backend ownership unavailable"))?;
        if !owners
            .roots
            .get(&token.root)
            .is_some_and(|owner| owner.generation == token.generation && !owner.walk_fallback)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                StaleManagedBackend,
            ));
        }
        let direct = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        if direct
            .keys()
            .any(|path| dunce::simplified(path) == token.root)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                StaleManagedBackend,
            ));
        }
        drop(direct);
        let admitted = admit()?;
        owners
            .roots
            .get_mut(&token.root)
            .expect("ownership checked above")
            .walk_fallback = true;
        // A newly admitted worker can wake immediately. It cannot publish its
        // progress until this ownership lock is released, so this queued
        // update cannot overwrite a later scanning or completion update.
        if admitted {
            let progress = Progress {
                root: status_root.clone(),
                phase: RefreshPhase::Queued,
                observed: 0,
                issues: 0,
                message: Some(format!("Using filesystem walk. {WALK_FALLBACK_STATUS}")),
                loading: None,
            };
            self.inner.progress.send_modify(|roots| {
                roots.insert(status_root, Arc::new(progress));
            });
        } else {
            self.inner.progress.send_if_modified(|roots| {
                let Some(progress) = roots.get_mut(&status_root) else {
                    return false;
                };
                let progress = Arc::make_mut(progress);
                if progress
                    .message
                    .as_deref()
                    .is_some_and(|message| message.ends_with(WALK_FALLBACK_STATUS))
                {
                    return false;
                }
                progress.message = Some(match progress.message.take() {
                    Some(message) => format!("{message}. {WALK_FALLBACK_STATUS}"),
                    None => WALK_FALLBACK_STATUS.to_owned(),
                });
                true
            });
        }
        Ok(admitted)
    }

    fn clear_walk_fallback_status(&self, root: &std::path::Path) {
        self.inner.progress.send_if_modified(|progress| {
            let Some(value) = progress.get_mut(root) else {
                return false;
            };
            let Some(message) = value.message.as_deref() else {
                return false;
            };
            let cleaned = if message == WALK_FALLBACK_STATUS {
                None
            } else if let Some(prefix) = message.strip_suffix(WALK_FALLBACK_STATUS) {
                prefix.strip_suffix(". ").map(str::to_owned)
            } else {
                return false;
            };
            Arc::make_mut(value).message = cleaned;
            true
        });
    }

    /// Replace provisional progress for a configured root without changing the index.
    pub fn progress(&self, progress: Progress) {
        self.progress_owned(None, progress);
    }

    /// Publish only if this managed classification still owns the root.
    #[doc(hidden)]
    pub fn managed_progress(&self, token: &ManagedBackendToken, progress: Progress) -> bool {
        self.progress_owned(Some(token), progress)
    }

    fn progress_owned(&self, token: Option<&ManagedBackendToken>, mut progress: Progress) -> bool {
        let finished = matches!(
            progress.phase,
            super::RefreshPhase::Complete | super::RefreshPhase::Failed
        );
        let finished_root = finished.then(|| progress.root.clone());
        if let Ok(Some(configured)) = matching_root(&self.inner.refresh.roots(), &progress.root) {
            progress.root = configured;
        }
        let Ok(owners) = self.inner.backend_owners.lock() else {
            return false;
        };
        if let Some(token) = token
            && (dunce::simplified(&progress.root) != token.root
                || !owners
                    .roots
                    .get(&token.root)
                    .is_some_and(|owner| owner.generation == token.generation))
        {
            return false;
        }
        if let Some(root) = finished_root {
            self.inner.preview.send_if_modified(|current| {
                let keys: Vec<_> = current.keys().cloned().collect();
                let Some(root) = matching_root(&keys, &root).ok().flatten() else {
                    return false;
                };
                let Some(frame) = current.get(&root) else {
                    return false;
                };
                let (generation, base) = (frame.generation, frame.base);
                if let Some(epoch) = frame.epoch {
                    let _ = self.inner.preview_pages.close(&root, generation, epoch);
                }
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
                current.insert(
                    root.clone(),
                    Arc::new(PreviewFrame {
                        generation,
                        base,
                        root,
                        json,
                        failed: false,
                        terminal: true,
                        epoch: None,
                        descriptor: None,
                    }),
                );
                true
            });
        }
        // Keep the backend choice locked through publication so a concurrent
        // backend transition cannot clear the annotation before it is stored.
        if owners
            .roots
            .get(dunce::simplified(&progress.root))
            .is_some_and(|owner| owner.walk_fallback)
            && progress
                .message
                .as_deref()
                .is_none_or(|message| !message.ends_with(WALK_FALLBACK_STATUS))
        {
            progress.message = Some(match progress.message {
                Some(message) => format!("{message}. {WALK_FALLBACK_STATUS}"),
                None => WALK_FALLBACK_STATUS.to_owned(),
            });
        }
        self.inner.progress.send_modify(|roots| {
            roots.insert(progress.root.clone(), Arc::new(progress));
        });
        true
    }

    /// Announce an available source only while that exact instance has not
    /// started a live traversal. A delayed supervisor notification must not
    /// overwrite newer scan progress or another source generation.
    #[doc(hidden)]
    pub fn direct_ready_progress(&self, root: &std::path::Path, instance: &str) {
        let Ok(roots) = self.inner.direct.lock() else {
            return;
        };
        let Some(backend) = roots
            .get(root)
            .filter(|backend| backend.instance == instance)
        else {
            return;
        };
        let Ok(live) = backend.live.lock() else {
            return;
        };
        if live.is_some() {
            return;
        }
        let progress = Progress {
            root: root.to_owned(),
            phase: RefreshPhase::Queued,
            observed: 0,
            issues: 0,
            message: Some(
                "Direct MFT available for an on-demand scan; completion is not established".into(),
            ),
            loading: None,
        };
        self.inner.progress.send_modify(|roots| {
            roots.insert(root.to_owned(), Arc::new(progress));
        });
    }

    /// Start one shared traversal for a combined service. Subscribers join
    /// this hub rather than competing for the underlying scan cursor.
    #[doc(hidden)]
    pub fn start_background_direct(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> io::Result<bool> {
        let roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let backend = roots
            .get(root)
            .filter(|backend| backend.instance == instance)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "direct MFT source changed"))?;
        backend.background.store(true, Ordering::Release);
        let mut reservation = backend
            .reservation
            .lock()
            .map_err(|_| io::Error::other("direct MFT reservation unavailable"))?;
        expire_direct_reservation(&mut reservation, Instant::now());
        if reservation.is_some() {
            return Ok(false);
        }
        let mut live = backend
            .live
            .lock()
            .map_err(|_| io::Error::other("direct MFT live state unavailable"))?;
        if let Some(hub) = live.as_mut() {
            return if hub.is_terminal() {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct MFT traversal requires a new generation",
                ))
            } else {
                hub.ensure_background_receiver();
                Ok(true)
            };
        }
        let identity = Arc::new(());
        let observer = direct_live_observer(
            self.clone(),
            root.to_owned(),
            instance.to_owned(),
            identity.clone(),
        );
        let (mut hub, receiver, start) = super::direct::live::DirectLiveHub::start_paused_observed(
            backend.sender.clone(),
            identity,
            Some(observer),
        );
        hub.keep_background_receiver(receiver);
        *live = Some(hub);
        start
            .send(())
            .map_err(|_| io::Error::other("direct MFT traversal did not start"))?;
        Ok(true)
    }

    /// Wait for this exact direct generation to finish its initial stream.
    /// The result remains provisional; callers must still verify the source.
    #[doc(hidden)]
    pub async fn wait_for_background_direct(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> io::Result<()> {
        use super::direct::live::DirectLiveEvent;
        let mut terminal = {
            let roots = self
                .inner
                .direct
                .lock()
                .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
            let backend = roots
                .get(root)
                .filter(|backend| backend.instance == instance)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "direct MFT source changed")
                })?;
            let live = backend
                .live
                .lock()
                .map_err(|_| io::Error::other("direct MFT live state unavailable"))?;
            let hub = live.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "direct MFT traversal has not started",
                )
            })?;
            hub.subscribe().1
        };
        loop {
            match terminal.borrow_and_update().as_deref() {
                Some(DirectLiveEvent::Finished { .. }) => return Ok(()),
                Some(DirectLiveEvent::Invalidated { .. }) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct MFT traversal was invalidated",
                    ));
                }
                Some(DirectLiveEvent::Batch { .. }) | None => {}
            }
            terminal.changed().await.map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT traversal stopped")
            })?;
        }
    }

    /// True only while the exact live generation has completed its traversal.
    #[doc(hidden)]
    pub fn background_direct_finished(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> io::Result<bool> {
        let roots = self
            .inner
            .direct
            .lock()
            .map_err(|_| io::Error::other("direct MFT registry unavailable"))?;
        let backend = roots
            .get(root)
            .filter(|backend| backend.instance == instance)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "direct MFT source changed"))?;
        let live = backend
            .live
            .lock()
            .map_err(|_| io::Error::other("direct MFT live state unavailable"))?;
        Ok(live
            .as_ref()
            .is_some_and(super::direct::live::DirectLiveHub::initial_finished))
    }

    /// A remote indexer may resend an older per-root status when another root
    /// changes. An active local direct stream owns that root's progress until
    /// it invalidates or its source is detached.
    #[doc(hidden)]
    pub fn bridged_progress(&self, progress: Progress) {
        let Ok(roots) = self.inner.direct.lock() else {
            return;
        };
        for (_, backend) in roots
            .iter()
            .filter(|(root, _)| dunce::simplified(root) == dunce::simplified(&progress.root))
        {
            let Ok(live) = backend.live.lock() else {
                return;
            };
            if live.as_ref().is_some_and(|hub| !hub.is_terminal()) {
                return;
            }
        }
        self.progress(progress);
    }

    /// Forget statuses from a disconnected indexer without disturbing an
    /// independently active direct traversal for the same root.
    #[doc(hidden)]
    pub fn clear_bridged_progress(&self, candidates: &[PathBuf]) {
        let Ok(direct) = self.inner.direct.lock() else {
            return;
        };
        let mut removable = Vec::new();
        let mut live_guards = Vec::new();
        let mut visited = BTreeSet::new();
        'candidate: for root in candidates {
            if !visited.insert(dunce::simplified(root).to_path_buf()) {
                continue;
            }
            for (_, backend) in direct
                .iter()
                .filter(|(candidate, _)| dunce::simplified(candidate) == dunce::simplified(root))
            {
                let Ok(live) = backend.live.lock() else {
                    continue 'candidate;
                };
                if live.as_ref().is_some_and(|hub| !hub.is_terminal()) {
                    continue 'candidate;
                }
                live_guards.push(live);
            }
            removable.push(root);
        }
        self.inner.progress.send_if_modified(|roots| {
            let mut changed = false;
            for root in removable {
                let keys: Vec<_> = roots.keys().cloned().collect();
                if let Ok(Some(key)) = matching_root(&keys, root) {
                    changed |= roots.remove(&key).is_some();
                }
            }
            changed
        });
    }

    /// Observe coalesced per-root progress without advancing the index.
    #[doc(hidden)]
    pub fn subscribe_progress(&self) -> watch::Receiver<BTreeMap<PathBuf, Arc<Progress>>> {
        self.inner.progress.subscribe()
    }

    fn publish_preview_frame(&self, mut frame: PreviewFrame) -> bool {
        self.inner.preview.send_if_modified(|current| {
            let previous = if let Some(exact) = current.get(&frame.root) {
                Some(exact)
            } else {
                let mut matches = current
                    .iter()
                    .filter(|(path, _)| dunce::simplified(path) == dunce::simplified(&frame.root));
                let first = matches.next().map(|(_, previous)| previous);
                if matches.next().is_some() {
                    eprintln!("zdirstat rejected a preview with an ambiguous root alias");
                    return false;
                }
                first
            };
            if previous.is_some_and(|previous| {
                frame.generation < previous.generation
                    || (frame.generation == previous.generation && previous.terminal)
            }) {
                return false;
            }
            if let Some(previous) = previous
                && frame.generation == previous.generation
                && let (Some(old), Some(next)) = (&previous.descriptor, &frame.descriptor)
                && (next.epoch < old.epoch
                    || (next.epoch == old.epoch
                        && (frame.base != previous.base
                            || next.revision < old.revision
                            || next.files_sized < old.files_sized
                            || next.files_found < old.files_found
                            || (old.discovery_complete
                                && (!next.discovery_complete
                                    || next.files_found != old.files_found)))))
            {
                return false;
            }
            if !current.contains_key(&frame.root) && current.len() >= MAX_PREVIEW_ROOTS {
                eprintln!("zdirstat preview root limit reached");
                return false;
            }
            let bytes = current
                .iter()
                .filter(|(root, _)| **root != frame.root)
                .fold(0usize, |sum, (_, old)| sum.saturating_add(old.json.len()));
            // Keep room for bounded error and clear frames when large active
            // previews consume the payload budget.
            if bytes.saturating_add(frame.json.len()) > MAX_PREVIEW_BYTES - MAX_STREAM_MESSAGE {
                if let Some(epoch) = frame.epoch.take() {
                    let _ = self
                        .inner
                        .preview_pages
                        .close(&frame.root, frame.generation, epoch);
                }
                frame.failed = true;
                frame.terminal = true;
                frame.descriptor = None;
                frame.json = serde_json::to_string(&StreamEvent::Preview {
                    generation: frame.generation,
                    instance: self.inner.force_instance.clone(),
                    base: frame.base,
                    root: frame.root.clone(),
                    snapshot: None,
                    paged: None,
                    problem: Some("Live previews exceed the service memory limit".into()),
                })
                .expect("preview error encodes");
            }
            current.insert(frame.root.clone(), Arc::new(frame));
            true
        })
    }

    /// Whether any live WebSocket client is currently subscribed to scan previews.
    pub fn has_preview_subscribers(&self) -> bool {
        self.inner.preview.receiver_count() > 0
    }

    /// Publish a bounded ephemeral frame without advancing the committed watermark.
    pub fn preview(&self, preview: crate::daemon::Preview) {
        use crate::daemon::Preview;
        match preview {
            Preview::Paged(handle) => {
                let generation = handle.generation;
                let base = handle.base;
                let root = handle.root.clone();
                let epoch = handle.epoch;
                let revision = handle.revision;
                let files_sized = handle.files_sized;
                let files_found = handle.files_found;
                let discovery_complete = handle.discovery_complete;
                let descriptor = super::PreviewDescriptor {
                    epoch,
                    revision,
                    files_sized,
                    files_found,
                    discovery_complete,
                };
                if let Err(error) = self
                    .inner
                    .preview_pages
                    .publish_with_pin(handle, self.has_preview_subscribers())
                {
                    eprintln!("zdirstat could not publish scan preview: {error}");
                    return;
                }
                let json = serde_json::to_string(&StreamEvent::Preview {
                    generation,
                    instance: self.inner.force_instance.clone(),
                    base,
                    root: root.clone(),
                    snapshot: None,
                    paged: Some(descriptor.clone()),
                    problem: None,
                })
                .expect("paged preview encodes");
                if !self.publish_preview_frame(PreviewFrame {
                    generation,
                    base,
                    root: root.clone(),
                    json,
                    failed: false,
                    terminal: false,
                    epoch: Some(epoch),
                    descriptor: Some(descriptor),
                }) {
                    let _ = self.inner.preview_pages.close(&root, generation, epoch);
                }
            }
            Preview::RemotePaged {
                generation,
                base,
                root,
                paged,
            } => {
                let epoch = paged.epoch;
                let descriptor = paged.clone();
                let json = serde_json::to_string(&StreamEvent::Preview {
                    generation,
                    instance: self.inner.force_instance.clone(),
                    base,
                    root: root.clone(),
                    snapshot: None,
                    paged: Some(paged),
                    problem: None,
                })
                .expect("remote paged preview encodes");
                self.publish_preview_frame(PreviewFrame {
                    generation,
                    base,
                    root,
                    json,
                    failed: false,
                    terminal: false,
                    epoch: Some(epoch),
                    descriptor: Some(descriptor),
                });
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
                        self.publish_preview_frame(PreviewFrame {
                            generation,
                            base,
                            root,
                            json,
                            failed: false,
                            terminal: false,
                            epoch: None,
                            descriptor: None,
                        });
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
                self.inner.preview.send_if_modified(|current| {
                    let Some((root, frame)) = current.iter().find(|(_, frame)| {
                        frame.generation == generation && !frame.failed && !frame.terminal
                    }) else {
                        return false;
                    };
                    let root = root.clone();
                    let base = frame.base;
                    if let Some(epoch) = frame.epoch {
                        let _ = self.inner.preview_pages.close(&root, generation, epoch);
                    }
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
                    current.insert(
                        root.clone(),
                        Arc::new(PreviewFrame {
                            generation,
                            base,
                            root,
                            json,
                            failed: false,
                            terminal: false,
                            epoch: None,
                            descriptor: None,
                        }),
                    );
                    true
                });
            }
            Preview::Failed {
                generation,
                base,
                root,
                message,
            } => {
                if let Some(frame) = self.inner.preview.borrow().get(&root)
                    && frame.generation == generation
                    && let Some(epoch) = frame.epoch
                {
                    let _ = self.inner.preview_pages.close(&root, generation, epoch);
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
                self.publish_preview_frame(PreviewFrame {
                    generation,
                    base,
                    root,
                    json,
                    failed: true,
                    terminal: true,
                    epoch: None,
                    descriptor: None,
                });
            }
        }
    }

    pub(super) fn stop(&self) {
        self.inner.shutdown.send_replace(true);
        if let Ok(roots) = self.inner.direct.lock() {
            for backend in roots.values() {
                backend.sender.shutdown();
            }
        }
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
            .route("/v1/cached-view", post(cached_view))
            .route(
                "/v1/ingest",
                post(ingest).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
            )
            .route("/v1/scoped-snapshot", post(scoped_snapshot))
            .route("/v1/query", post(query))
            .route("/v1/root-query", post(root_query))
            .route("/v1/index-report", post(index_report))
            .route("/v2/freshness/start", post(freshness_start))
            .route("/v2/freshness/step", post(freshness_step))
            .route("/v2/freshness/close", post(freshness_close))
            .route("/v1/directory", post(directory_page))
            .route("/v2/mft/roots", get(direct_roots))
            .route("/v2/mft/directory", post(direct_directory_page))
            .route("/v2/mft/verify", post(direct_verify))
            .route("/v2/mft/restart", post(direct_restart))
            .route("/v2/mft/restart/status", post(direct_restart_status))
            .route("/v2/mft/stream", get(direct_stream_upgrade))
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
            .route("/v1/root-sorted-directory", post(root_sorted_directory))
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
            .route("/v2/preview/directory", post(preview_directory))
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
    #[error("freshness session is unavailable")]
    MissingFreshness,
    #[error("too many freshness sessions")]
    FreshnessLimit,
    #[error("refresh retained stale or invalid entries")]
    StaleFreshness,
    #[error("{0}")]
    SearchInput(&'static str),
    #[error("the first committed scan is pending; retry after the root is indexed")]
    FirstScan,
    #[error("{0}")]
    IndexLimit(String),
    #[error("index read failed")]
    Internal,
    #[error("direct MFT worker is busy")]
    DirectBusy,
    #[error("direct MFT worker is unavailable")]
    DirectUnavailable,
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
            Self::MissingFreshness => (StatusCode::NOT_FOUND, "freshness_session_missing"),
            Self::FreshnessLimit => (StatusCode::TOO_MANY_REQUESTS, "freshness_sessions_full"),
            Self::StaleFreshness => (StatusCode::UNPROCESSABLE_ENTITY, "freshness_stale"),
            Self::SearchInput(_) => (StatusCode::BAD_REQUEST, "invalid_query"),
            Self::FirstScan => (StatusCode::SERVICE_UNAVAILABLE, "first_scan"),
            Self::IndexLimit(_) => (StatusCode::UNPROCESSABLE_ENTITY, "index_limit"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "index_read_failed"),
            Self::DirectBusy => (StatusCode::TOO_MANY_REQUESTS, "direct_mft_busy"),
            Self::DirectUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "direct_mft_unavailable"),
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
            let indexed = read.roots()?;
            let configured: BTreeSet<_> = configured
                .iter()
                .map(|root| {
                    let unique = configured
                        .iter()
                        .filter(|candidate| dunce::simplified(candidate) == dunce::simplified(root))
                        .count()
                        == 1;
                    if unique {
                        matching_root(&indexed, root)
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| root.clone())
                    } else {
                        root.clone()
                    }
                })
                .collect();
            let paths: BTreeSet<_> = indexed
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

fn retained_unobserved_snapshot(
    snapshot: crate::snapshot::Snapshot,
    ancestor_issues: Vec<crate::snapshot::ScanIssue>,
) -> SnapshotData {
    let root = snapshot.root().path.clone();
    let mut data = SnapshotData::from_snapshot(snapshot, None, Vec::new());
    for entry in &mut data.entries {
        entry.stale = true;
    }
    for issue in ancestor_issues {
        let projected = crate::snapshot::project_ancestor_issue(&issue, &root);
        if !data.issues.contains(&projected) {
            data.issues.push(projected);
        }
    }
    data.issues.push(crate::snapshot::ScanIssue {
        path: root,
        kind: std::io::ErrorKind::WouldBlock,
        message: crate::snapshot::RETAINED_REFRESH_ISSUE.into(),
    });
    data
}

fn retained_observations(snapshot: crate::snapshot::Snapshot) -> Option<SnapshotData> {
    let root = snapshot.root().id;
    let has_observed_descendants = snapshot
        .entries()
        .any(|entry| entry.id != root && entry.observed_at.is_some());
    has_observed_descendants.then(|| retained_unobserved_snapshot(snapshot, Vec::new()))
}

fn snapshot_sync(
    refresh: &dyn Refresh,
    indexed_root: &std::path::Path,
    fallback_scope: &std::path::Path,
    data: &SnapshotData,
) -> SnapshotSync {
    const MAX_INCOMPLETE_DIRS: usize = 4096;
    let scope_path = data
        .entries
        .iter()
        .find(|entry| entry.id == data.root)
        .map_or(fallback_scope, |entry| entry.path.as_path());
    let mut sync = refresh
        .scope_sync(indexed_root, scope_path)
        .unwrap_or_default();
    let mut incomplete_dirs = Vec::new();
    let mut has_stale_or_incomplete = false;
    let mut overflowed = false;
    for entry in &data.entries {
        if entry.stale
            || (entry.id == data.root && entry.coverage != crate::snapshot::Coverage::Complete)
        {
            has_stale_or_incomplete = true;
        }
        if entry.kind == crate::snapshot::EntryKind::Directory
            && (entry.coverage != crate::snapshot::Coverage::Complete || entry.stale)
        {
            has_stale_or_incomplete = true;
            if incomplete_dirs.len() < MAX_INCOMPLETE_DIRS {
                incomplete_dirs.push(entry.id);
            } else {
                overflowed = true;
            }
        }
    }
    if overflowed {
        sync.watched = false;
        sync.fresh = false;
    }
    if has_stale_or_incomplete {
        sync.fresh = false;
    }
    sync.incomplete_dirs = incomplete_dirs;
    sync
}

async fn ingest(
    State(api): State<Api>,
    request: Result<Json<IngestRequest>, JsonRejection>,
) -> Result<Json<IngestResponse>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let kind = match request {
        IngestRequest::Delta { scope, changes } => crate::daemon::ClientIngestKind::Delta {
            scope,
            changes: changes.into_iter().map(Into::into).collect(),
        },
        IngestRequest::FullRoot { root, entries } => crate::daemon::ClientIngestKind::FullRoot {
            root,
            entries: entries
                .into_iter()
                .map(|entry| (entry.observation.into(), entry.coverage))
                .collect(),
        },
    };
    let Some(receiver) = api.inner.refresh.ingest(kind) else {
        return Ok(Json(IngestResponse {
            accepted: false,
            committed_changes: 0,
            revision: None,
            watching: false,
            deferred: false,
            read_only: true,
        }));
    };
    let report = match timeout(REQUEST_TIMEOUT, receiver).await {
        Ok(Ok(Ok(report))) => report,
        Ok(Ok(Err(_))) | Ok(Err(_)) | Err(_) => {
            return Ok(Json(IngestResponse {
                accepted: false,
                committed_changes: 0,
                revision: None,
                watching: false,
                deferred: true,
                read_only: false,
            }));
        }
    };
    Ok(Json(IngestResponse {
        accepted: report.accepted,
        committed_changes: report.committed_changes,
        revision: report.revision,
        watching: report.watching,
        deferred: report.deferred,
        read_only: false,
    }))
}

async fn cached_view(
    State(api): State<Api>,
    request: Result<Json<CachedViewRequest>, JsonRejection>,
) -> Result<Response, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if !request.min_width.is_finite()
        || !request.min_height.is_finite()
        || request.min_width <= 0.0
        || request.min_height <= 0.0
    {
        return Err(Failure::BadRequest);
    }
    let roots = api.inner.refresh.roots();
    let configured_root = containing_root(&roots, &request.path);
    let configured = configured_root.is_some();
    let refresh = Arc::clone(&api.inner.refresh);
    api.read(move |read| {
        let watermark = read.watermark();
        let indexed = read
            .roots()?
            .into_iter()
            .filter(|candidate| {
                configured_root.as_ref().is_none_or(|configured| {
                    candidate.components().count() >= configured.components().count()
                }) && (dunce::simplified(candidate) == dunce::simplified(&request.path)
                    || super::mutation_path_in_scope(
                        dunce::simplified(candidate),
                        dunce::simplified(&request.path),
                    ))
            })
            .max_by_key(|candidate| candidate.components().count());
        let Some(indexed) = indexed else {
            drop(read);
            let response = CachedViewResponse {
                watermark,
                outcome: CachedViewOutcome::Unindexed { configured },
            };
            let bytes = serde_json::to_vec(&response).map_err(|_| Failure::Internal)?;
            return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
        };
        let lookup_path = if dunce::simplified(&indexed) == dunce::simplified(&request.path) {
            indexed.clone()
        } else {
            indexed.join(
                dunce::simplified(&request.path)
                    .strip_prefix(dunce::simplified(&indexed))
                    .map_err(|_| Failure::BadRequest)?,
            )
        };
        let Some(entry) = read.by_path(&indexed, &lookup_path)? else {
            drop(read);
            let response = CachedViewResponse {
                watermark,
                outcome: CachedViewOutcome::Unindexed { configured },
            };
            let bytes = serde_json::to_vec(&response).map_err(|_| Failure::Internal)?;
            return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
        };
        let Some(reference_at) = read.root_reference(&indexed)? else {
            drop(read);
            let response = CachedViewResponse {
                watermark,
                outcome: CachedViewOutcome::Unindexed { configured },
            };
            let bytes = serde_json::to_vec(&response).map_err(|_| Failure::Internal)?;
            return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
        };
        let sync = refresh
            .scope_sync(&indexed, &entry.entry.path)
            .unwrap_or_default();
        let outcome = match entry.entry.kind {
            crate::snapshot::EntryKind::File => {
                if !entry.entry.stale && entry.entry.coverage == crate::snapshot::Coverage::Complete
                {
                    CachedViewOutcome::FreshFile {
                        entry: entry.entry,
                        reference_at,
                        sync,
                    }
                } else {
                    CachedViewOutcome::NeedsDelta { sync }
                }
            }
            crate::snapshot::EntryKind::Directory => {
                let clean = !entry.entry.stale
                    && entry.entry.coverage == crate::snapshot::Coverage::Complete
                    && entry.direct_coverage == crate::snapshot::Coverage::Complete
                    && sync.fresh
                    && sync.dirty_paths.is_empty();
                if clean {
                    let issues = read.scoped_scan_issues(&indexed, &entry.entry.path, &|| false)?;
                    let treemap = crate::map::Treemap::with_physical_footprint(
                        request.min_width,
                        request.min_height,
                    )
                    .with_age_source(request.age_source);
                    let layout_request = crate::map::LayoutRequest {
                        root: entry.entry.id,
                        metric: request.metric,
                        bounds: request.bounds,
                    };
                    match treemap.layout_pinned_cached(
                        &read,
                        &indexed,
                        entry,
                        layout_request,
                        reference_at,
                        crate::map::StagedTreeLimits {
                            max_children: u32::MAX,
                            max_retained: 100_000,
                        },
                        &|| false,
                    ) {
                        Ok(projection) if issues.is_empty() => CachedViewOutcome::FreshDirectory {
                            layout: projection.layout,
                            entries: projection.entries.into_values().collect(),
                            reference_at: projection.reference_at,
                            unknown_count: projection.unknown_count.map(|count| count as u64),
                            issues,
                            sync,
                        },
                        _ => CachedViewOutcome::NeedsDelta { sync },
                    }
                } else {
                    CachedViewOutcome::NeedsDelta { sync }
                }
            }
            _ => CachedViewOutcome::NeedsDelta { sync },
        };
        drop(read);
        let response = CachedViewResponse { watermark, outcome };
        let bytes = serde_json::to_vec(&response).map_err(|_| Failure::Internal)?;
        Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
    })
    .await
}

async fn snapshot(
    State(api): State<Api>,
    request: Result<Json<RootRequest>, JsonRejection>,
) -> Result<Response, Failure> {
    let Json(RootRequest { root }) = request.map_err(|_| Failure::BadRequest)?;
    let roots = api.inner.refresh.roots();
    let configured_root = containing_root(&roots, &root);
    let configured = configured_root.is_some();
    let refresh = Arc::clone(&api.inner.refresh);
    api.read(move |read| {
        let indexed = read
            .roots()?
            .into_iter()
            .filter(|candidate| {
                configured_root.as_ref().is_none_or(|configured| {
                    candidate.components().count() >= configured.components().count()
                }) && (dunce::simplified(candidate) == dunce::simplified(&root)
                    || super::mutation_path_in_scope(
                        dunce::simplified(candidate),
                        dunce::simplified(&root),
                    ))
            })
            .max_by_key(|candidate| candidate.components().count());
        let indexed = match indexed {
            Some(indexed) => indexed,
            None if configured => configured_root.unwrap(),
            None => return Err(Failure::MissingRoot),
        };
        let snapshot = if dunce::simplified(&indexed) == dunce::simplified(&root) {
            match read.snapshot(&indexed)? {
                Some(snapshot)
                    if configured
                        && snapshot.root().coverage == crate::snapshot::Coverage::Unobserved
                        && !snapshot.root().stale =>
                {
                    match read.completed_scan(&indexed)? {
                        None => retained_observations(snapshot),
                        Some(scan) if scan.issues.is_empty() => {
                            Some(retained_unobserved_snapshot(snapshot, Vec::new()))
                        }
                        Some(scan) => Some(SnapshotData::from_snapshot(
                            snapshot,
                            Some(scan),
                            read.completed_subtree_scans(&indexed)?,
                        )),
                    }
                }
                Some(snapshot) => Some(SnapshotData::from_snapshot(
                    snapshot,
                    read.completed_scan(&indexed)?,
                    read.completed_subtree_scans(&indexed)?,
                )),
                None if configured => None,
                None => return Err(Failure::MissingRoot),
            }
        } else {
            match read.by_path(
                &indexed,
                &indexed.join(
                    dunce::simplified(&root)
                        .strip_prefix(dunce::simplified(&indexed))
                        .map_err(|_| Failure::BadRequest)?,
                ),
            )? {
                Some(entry)
                    if configured
                        && entry.entry.kind == crate::snapshot::EntryKind::Directory
                        && entry.entry.coverage == crate::snapshot::Coverage::Unobserved
                        && !entry.entry.stale =>
                {
                    match read.completed_scan(&indexed)? {
                        None => {
                            let prior = read.completed_subtree_scan(&indexed, entry.entry.id)?;
                            if prior.as_ref().is_some_and(|scan| {
                                dunce::simplified(&scan.path)
                                    == dunce::simplified(&entry.entry.path)
                            }) {
                                read.snapshot_subtree(&indexed, entry.entry.id)?
                                    .map(|subtree| {
                                        retained_unobserved_snapshot(subtree, Vec::new())
                                    })
                            } else {
                                read.snapshot_subtree(&indexed, entry.entry.id)?
                                    .and_then(retained_observations)
                            }
                        }
                        Some(scan) if scan.issues.is_empty() => read
                            .snapshot_subtree(&indexed, entry.entry.id)?
                            .map(|subtree| retained_unobserved_snapshot(subtree, Vec::new())),
                        Some(scan) => {
                            let scope = dunce::simplified(&entry.entry.path);
                            let ancestors: Vec<_> = scan
                                .issues
                                .into_iter()
                                .filter(|issue| {
                                    let path = dunce::simplified(&issue.path);
                                    path != scope && scope.starts_with(path)
                                })
                                .collect();
                            read.snapshot_subtree(&indexed, entry.entry.id)?
                                .map(|subtree| {
                                    if ancestors.is_empty() {
                                        SnapshotData::from_snapshot(subtree, None, Vec::new())
                                    } else {
                                        retained_unobserved_snapshot(subtree, ancestors)
                                    }
                                })
                        }
                    }
                }
                Some(entry) if entry.entry.kind == crate::snapshot::EntryKind::Directory => read
                    .snapshot_subtree(&indexed, entry.entry.id)?
                    .map(|subtree| SnapshotData::from_snapshot(subtree, None, Vec::new())),
                Some(_) => return Err(Failure::BadRequest),
                None if configured => None,
                None => return Err(Failure::MissingDirectory),
            }
        };
        // Release the pinned SQLite read before serializing the response.
        let watermark = read.watermark();
        drop(read);
        let sync = snapshot
            .as_ref()
            .map(|data| snapshot_sync(refresh.as_ref(), &indexed, &root, data));
        let response = SnapshotResponse {
            watermark,
            snapshot,
            sync,
        };
        let bytes = serde_json::to_vec(&response).map_err(|_| Failure::Internal)?;
        Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
    })
    .await
}

async fn scoped_snapshot(
    State(api): State<Api>,
    request: Result<Json<super::ScopedSnapshotAtRequest>, JsonRejection>,
) -> Result<Response, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let refresh = Arc::clone(&api.inner.refresh);
    api.read(move |read| {
        if request
            .watermark
            .is_some_and(|expected| expected != read.watermark())
        {
            return Err(Failure::Changed);
        }
        let root = indexed_root(&read, &request.root)?;
        let scope = report::scope_in_root(&request.scope, &root).ok_or(Failure::BadRequest)?;
        let snapshot = read
            .snapshot_scope(&root, &scope)?
            .ok_or(Failure::MissingDirectory)?;
        let watermark = read.watermark();
        drop(read);
        let data = SnapshotData::from_snapshot(snapshot, None, Vec::new());
        let sync = Some(snapshot_sync(refresh.as_ref(), &root, &scope, &data));
        let response = SnapshotResponse {
            watermark,
            snapshot: Some(data),
            sync,
        };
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
                    | index::Error::Invalid("candidate scan evidence unavailable")
                    | index::Error::Invalid("candidate root identity requires a complete scan"),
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
        instance: Some(api.inner.stream_instance.clone()),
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

async fn root_sorted_directory(
    State(api): State<Api>,
    request: Result<Json<super::RootSortedDirectoryRequest>, JsonRejection>,
) -> Result<Json<super::SortedDirectoryPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || (request.after.is_some() && request.before.is_some())
        || (request.last && (request.after.is_some() || request.before.is_some()))
    {
        return Err(Failure::BadRequest);
    }
    Ok(Json(
        api.read(move |read| {
            let root = indexed_root(&read, &request.root)?;
            if request.revision == Revision(0) || read.root_revision(&root)? != request.revision {
                return Err(Failure::Changed);
            }
            let inner = request.into_sorted_directory_request(root, read.watermark());
            super::sorted_directory::sorted_directory(&read, &inner)?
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

async fn direct_roots(
    State(api): State<Api>,
) -> Result<Json<Vec<super::direct::mft::DirectRoot>>, Failure> {
    let roots = api.inner.direct.lock().map_err(|_| Failure::Internal)?;
    Ok(Json(
        roots
            .iter()
            .map(|(root, backend)| super::direct::mft::DirectRoot {
                root: root.clone(),
                instance: backend.instance.clone(),
                provisional: true,
                startup: backend.sender.startup_status(),
            })
            .collect(),
    ))
}

async fn direct_restart(
    State(api): State<Api>,
    request: Result<Json<super::direct::mft::DirectVerifyRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<super::direct::mft::DirectRestartTicket>), Failure> {
    use super::direct::mft::{DirectRestartState, DirectRestartStatus, DirectRestartTicket};
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if request.instance.len() != 32
        || !request
            .instance
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Failure::BadRequest);
    }
    let backend = api
        .inner
        .direct
        .lock()
        .map_err(|_| Failure::Internal)?
        .get(&request.root)
        .cloned()
        .ok_or(Failure::MissingRoot)?;
    if backend.instance != request.instance {
        return Err(Failure::Changed);
    }
    let restarter = backend.restarter.ok_or(Failure::DirectUnavailable)?;
    let ticket = direct_instance().map_err(|_| Failure::Internal)?;
    let root = request.root.clone();
    let reservation = backend.reservation.clone();
    let receiver = {
        let mut tickets = api
            .inner
            .direct_restarts
            .lock()
            .map_err(|_| Failure::Internal)?;
        if tickets.contains_key(&ticket) {
            return Err(Failure::Internal);
        }
        if tickets.len() >= MAX_FORCED_REFRESHES {
            if let Some(done) = tickets.iter().find_map(|(key, value)| {
                (!matches!(value.state, DirectRestartState::Pending)).then(|| key.clone())
            }) {
                tickets.remove(&done);
            } else {
                return Err(Failure::ForceBusy);
            }
        }
        let mut pending = reservation.lock().map_err(|_| Failure::Internal)?;
        expire_direct_reservation(&mut pending, Instant::now());
        if pending.is_some() {
            return Err(Failure::ForceBusy);
        }
        *pending = Some(DirectStreamReservation {
            ticket: ticket.clone(),
            bridge: false,
            instance: None,
            expires: None,
        });
        let receiver = match restarter.try_restart(&request.instance) {
            Ok(receiver) => receiver,
            Err(error) => {
                *pending = None;
                return Err(match error.kind() {
                    io::ErrorKind::WouldBlock => Failure::ForceBusy,
                    io::ErrorKind::NotFound => Failure::Changed,
                    _ => Failure::DirectUnavailable,
                });
            }
        };
        tickets.insert(
            ticket.clone(),
            DirectRestartStatus {
                root: request.root,
                previous: request.instance,
                state: DirectRestartState::Pending,
            },
        );
        receiver
    };
    let worker = api.clone();
    let ticket_id = ticket.clone();
    tokio::spawn(async move {
        let state = match receiver.await {
            Ok(Ok(instance)) => {
                let ready = worker.inner.direct.lock().ok().is_some_and(|roots| {
                    let Some(backend) = roots.get(&root) else {
                        return false;
                    };
                    if backend.instance != instance
                        || !Arc::ptr_eq(&backend.reservation, &reservation)
                    {
                        return false;
                    }
                    let Ok(mut pending) = reservation.lock() else {
                        return false;
                    };
                    let Some(pending) = pending.as_mut().filter(|pending| {
                        pending.ticket == ticket_id && pending.instance.is_none()
                    }) else {
                        return false;
                    };
                    pending.instance = Some(instance.clone());
                    pending.expires = Some(Instant::now() + DIRECT_RESERVATION_TIME);
                    true
                });
                if ready {
                    DirectRestartState::Ready { instance }
                } else {
                    DirectRestartState::Failed {
                        message: "direct MFT source changed before reservation".into(),
                    }
                }
            }
            Ok(Err(error)) => DirectRestartState::Failed {
                message: error.to_string(),
            },
            Err(_) => DirectRestartState::Failed {
                message: "direct MFT supervisor stopped".into(),
            },
        };
        if matches!(state, DirectRestartState::Failed { .. })
            && let Ok(mut pending) = reservation.lock()
            && pending
                .as_ref()
                .is_some_and(|pending| pending.ticket == ticket_id)
        {
            *pending = None;
        }
        if let Ok(mut tickets) = worker.inner.direct_restarts.lock()
            && let Some(status) = tickets.get_mut(&ticket_id)
        {
            status.state = state;
        }
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(DirectRestartTicket { id: ticket }),
    ))
}

async fn direct_restart_status(
    State(api): State<Api>,
    request: Result<Json<super::direct::mft::DirectRestartTicket>, JsonRejection>,
) -> Result<Json<super::direct::mft::DirectRestartStatus>, Failure> {
    let Json(ticket) = request.map_err(|_| Failure::BadRequest)?;
    if ticket.id.len() != 32 || !ticket.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Failure::BadRequest);
    }
    api.inner
        .direct_restarts
        .lock()
        .map_err(|_| Failure::Internal)?
        .get(&ticket.id)
        .cloned()
        .map(Json)
        .ok_or(Failure::MissingForce)
}

async fn direct_verify(
    State(api): State<Api>,
    request: Result<Json<super::direct::mft::DirectVerifyRequest>, JsonRejection>,
) -> Result<Json<super::direct::mft::DirectVerifyReply>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if request.instance.len() != 32
        || !request
            .instance
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Failure::BadRequest);
    }
    let backend = api
        .inner
        .direct
        .lock()
        .map_err(|_| Failure::Internal)?
        .get(&request.root)
        .cloned()
        .ok_or(Failure::MissingRoot)?;
    if request.instance != backend.instance {
        return Err(Failure::Changed);
    }
    backend
        .sender
        .verify()
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::InvalidInput => Failure::BadRequest,
            io::ErrorKind::InvalidData => Failure::Changed,
            io::ErrorKind::NotFound => Failure::MissingDirectory,
            io::ErrorKind::PermissionDenied => Failure::RefreshScope,
            io::ErrorKind::WouldBlock => Failure::DirectBusy,
            _ => Failure::DirectUnavailable,
        })?;
    let current = api
        .inner
        .direct
        .lock()
        .map_err(|_| Failure::Internal)?
        .get(&request.root)
        .is_some_and(|current| current.instance == backend.instance);
    if !current {
        return Err(Failure::Changed);
    }
    Ok(Json(super::direct::mft::DirectVerifyReply {
        instance: backend.instance,
    }))
}

async fn direct_directory_page(
    State(api): State<Api>,
    request: Result<Json<super::direct::mft::DirectDirectoryRequest>, JsonRejection>,
) -> Result<Json<super::direct::mft::DirectDirectoryReply>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || (request.instance.is_none() && (request.directory.is_some() || request.cursor.is_some()))
    {
        return Err(Failure::BadRequest);
    }
    let backend = api
        .inner
        .direct
        .lock()
        .map_err(|_| Failure::Internal)?
        .get(&request.root)
        .cloned()
        .ok_or(Failure::MissingRoot)?;
    if request
        .instance
        .as_ref()
        .is_some_and(|instance| instance != &backend.instance)
    {
        return Err(Failure::Changed);
    }
    let page = backend
        .sender
        .page(
            request.directory.map_or(1, |id| id.0),
            request.cursor,
            4096,
            request.limit as usize,
        )
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::InvalidInput => Failure::BadRequest,
            io::ErrorKind::InvalidData => Failure::Changed,
            io::ErrorKind::NotFound => Failure::MissingDirectory,
            io::ErrorKind::PermissionDenied => Failure::RefreshScope,
            io::ErrorKind::WouldBlock => Failure::DirectBusy,
            _ => Failure::DirectUnavailable,
        })?;
    let current = api
        .inner
        .direct
        .lock()
        .map_err(|_| Failure::Internal)?
        .get(&request.root)
        .is_some_and(|current| current.instance == backend.instance);
    if !current {
        return Err(Failure::Changed);
    }
    Ok(Json(super::direct::mft::DirectDirectoryReply {
        instance: backend.instance,
        provisional: true,
        page,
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

async fn preview_directory(
    State(api): State<Api>,
    request: Result<Json<super::PreviewDirectoryRequest>, JsonRejection>,
) -> Result<Json<super::PreviewDirectoryPage>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if request.instance != api.inner.force_instance
        || !(1..=MAX_QUERY_PAGE).contains(&request.limit)
        || (request.after.is_some() && request.before.is_some())
    {
        return Err(Failure::BadRequest);
    }
    let permit = api
        .inner
        .readers
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Failure::Internal)?;
    let registry = api.inner.preview_pages.clone();
    let refresh = api.inner.refresh.clone();
    let revision = request.revision;
    let page = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match registry.directory(&request) {
            Ok(Some(page)) => Ok(super::PreviewDirectoryPage {
                ancestors: page.ancestors,
                page: super::DirectoryPage {
                    watermark: revision,
                    reference_at: page.reference_at,
                    directory: page.directory,
                    children: page.children,
                    next: page.next,
                    previous: page.previous,
                },
            }),
            Ok(None) => Err(Failure::MissingDirectory),
            Err(crate::index::preview::PreviewReadError::Changed) => {
                refresh.preview_page(request).map_err(|_| Failure::Changed)
            }
            Err(crate::index::preview::PreviewReadError::Index(error)) => Err(error.into()),
        }
    })
    .await
    .map_err(|_| Failure::Internal)??;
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
        instance: Some(api.inner.stream_instance.clone()),
    }))
}

fn freshness_failure(error: io::Error) -> Failure {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::Interrupted => Failure::MissingFreshness,
        io::ErrorKind::WouldBlock => Failure::FreshnessLimit,
        io::ErrorKind::InvalidInput => Failure::BadRequest,
        io::ErrorKind::InvalidData => Failure::StaleFreshness,
        _ => Failure::Internal,
    }
}

async fn freshness_start(
    State(api): State<Api>,
    request: Result<Json<super::freshness_session::Start>, JsonRejection>,
) -> Result<Json<super::freshness_session::Started>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    let watermark = request.watermark;
    let verifier = api
        .read(move |read| {
            if read.watermark() != watermark {
                return Err(Failure::Changed);
            }
            let root = indexed_root(&read, &request.root)?;
            if read.root_revision(&root)? == Revision(0) {
                return Err(Failure::MissingRoot);
            }
            super::freshness_session::FreshnessSession::new(read, root, watermark, request.scope)
                .map_err(freshness_failure)
        })
        .await?;
    let scope = verifier.scope().map(std::path::Path::to_path_buf);
    let session = api
        .inner
        .freshness_sessions
        .insert(verifier)
        .map_err(freshness_failure)?;
    Ok(Json(super::freshness_session::Started {
        session,
        watermark,
        scope,
    }))
}

async fn freshness_step(
    State(api): State<Api>,
    request: Result<Json<super::freshness_session::Step>, JsonRejection>,
) -> Result<Json<super::freshness_session::FreshnessProgress>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if request.session.len() != 32 || !request.session.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Failure::BadRequest);
    }
    let permit = api
        .inner
        .freshness_steps
        .clone()
        .try_acquire_owned()
        .map_err(|_| Failure::FreshnessLimit)?;
    let sessions = api.inner.freshness_sessions.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = sessions.step(&request.session, request.ordinal);
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::InvalidData)
        {
            let _ = sessions.remove(&request.session);
        }
        result
    })
    .await
    .map_err(|_| Failure::Internal)?;
    Ok(Json(result.map_err(freshness_failure)?))
}

async fn freshness_close(
    State(api): State<Api>,
    request: Result<Json<super::freshness_session::Close>, JsonRejection>,
) -> Result<Json<bool>, Failure> {
    let Json(request) = request.map_err(|_| Failure::BadRequest)?;
    if request.session.len() != 32 || !request.session.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Failure::BadRequest);
    }
    api.inner
        .freshness_sessions
        .remove(&request.session)
        .map_err(freshness_failure)?;
    Ok(Json(true))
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
    let requested_scope = request.query.scope.clone();
    let pending_scope = request.cursor.is_none()
        && requested_scope.as_ref().is_some_and(|scope| {
            dunce::canonicalize(scope)
                .is_ok_and(|path| path.is_dir() && containing_root(&roots, &path).is_some())
        });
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
                    read.completed_scan(root)
                        .map(|scan| pending && scan.is_none())
                })?;
            let first_scan = if first_scan
                && let (Some(scope), Some(owner)) = (&request.query.scope, configured.first())
            {
                // An uncommitted configured root owns its scope ahead of a
                // less-specific committed root.
                !read.roots()?.into_iter().any(|root| {
                    root.components().count() > owner.components().count()
                        && report::scope_in_root(scope, &root).is_some()
                })
            } else {
                first_scan
            };
            let unobserved_scope = if let Some(scope) = &request.query.scope
                && let Some(owner) = containing_root(&configured, scope)
            {
                let indexed = read
                    .roots()?
                    .into_iter()
                    .filter(|root| {
                        root.components().count() >= owner.components().count()
                            && report::scope_in_root(scope, root).is_some()
                    })
                    .max_by_key(|root| root.components().count());
                if let Some(indexed) = indexed {
                    let path = report::scope_in_root(scope, &indexed).expect("scope was checked");
                    read.by_path(&indexed, &path)?.is_some_and(|entry| {
                        entry.entry.coverage == crate::snapshot::Coverage::Unobserved
                            && !entry.entry.stale
                    }) && read
                        .completed_scan(&indexed)?
                        .is_none_or(|scan| scan.issues.is_empty())
                } else {
                    false
                }
            } else {
                false
            };
            Ok((page, first_scan || unobserved_scope))
        })
        .await?;
    if catch_up && matches!(page, Ok(_) | Err(report::Error::Unindexed(_))) {
        for root in roots {
            let target = requested_scope
                .as_ref()
                .and_then(|scope| {
                    let path = dunce::canonicalize(scope).ok()?;
                    let path = if path.is_dir() {
                        path
                    } else {
                        path.parent()?.to_path_buf()
                    };
                    containing_root(std::slice::from_ref(&root), &path).map(|_| {
                        if dunce::simplified(&path) == dunce::simplified(&root) {
                            root.clone()
                        } else {
                            path
                        }
                    })
                })
                .unwrap_or(root);
            request_refresh(&api, target);
        }
    }
    if first_scan && matches!(&page, Ok(page) if scoped || page.revision == Revision(0)) {
        return Err(Failure::FirstScan);
    }
    match page {
        Ok(page) => Ok(Json(page)),
        Err(report::Error::Changed { .. } | report::Error::Restart) => Err(Failure::Changed),
        Err(report::Error::Invalid(reason)) => Err(Failure::SearchInput(reason)),
        Err(report::Error::Unindexed(_)) if first_scan || pending_scope => Err(Failure::FirstScan),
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
    let roots = api.inner.refresh.roots();
    if roots.is_empty() {
        let requested = root.clone();
        if api
            .read(move |read| Ok(indexed_root(&read, &requested).is_ok()))
            .await?
        {
            return Ok((StatusCode::TOO_MANY_REQUESTS, Json(RefreshReply::Busy)));
        }
    }
    let root = if let Some(exact) = matching_root(&roots, &root)? {
        exact
    } else {
        // Resolve links on the server, then check the resolved path again so a
        // nested symlink cannot extend the configured scan scope.
        let resolved = dunce::canonicalize(&root).map_err(|_| Failure::RefreshScope)?;
        if !resolved.is_dir() || containing_root(&roots, &resolved).is_none() {
            return Err(Failure::RefreshScope);
        }
        resolved
    };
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
    let roots = if let Some(roots) = api.inner.refresh.roots_if_available() {
        roots
    } else {
        let requested = root.clone();
        if api
            .read(move |read| match indexed_root(&read, &requested) {
                Ok(_) => Ok(true),
                Err(Failure::MissingRoot) => Ok(false),
                Err(error) => Err(error),
            })
            .await?
        {
            // An indexer bridge can still be connecting. Indexed data is not
            // authorization to refresh, but a retryable response avoids
            // misreporting its temporarily unavailable scope as forbidden.
            return Err(Failure::ForceBusy);
        }
        return Err(Failure::RefreshScope);
    };
    let root = matching_root(&roots, &root)?.ok_or(Failure::RefreshScope)?;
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
    let (root, path) = reconcile_scope(&api.inner.refresh.roots(), &root, path.as_deref())?;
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

// Only normalize equivalent native spellings, never resolve links. Preserve
// the configured root spelling when forwarding a permitted descendant.
fn reconcile_scope(
    roots: &[PathBuf],
    requested: &std::path::Path,
    path: Option<&std::path::Path>,
) -> Result<(PathBuf, Option<PathBuf>), Failure> {
    let root = matching_root(roots, requested)?.ok_or(Failure::RefreshScope)?;
    let path = path
        .map(|path| {
            let requested = dunce::simplified(requested);
            let path = dunce::simplified(path);
            if !super::mutation_path_in_scope(requested, path) {
                return Err(Failure::RefreshScope);
            }
            let relative = path
                .strip_prefix(requested)
                .map_err(|_| Failure::RefreshScope)?;
            Ok(root.join(relative))
        })
        .transpose()?;
    Ok((root, path))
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

fn containing_root(roots: &[PathBuf], requested: &std::path::Path) -> Option<PathBuf> {
    roots
        .iter()
        .filter(|root| {
            dunce::simplified(root) == dunce::simplified(requested)
                || super::mutation_path_in_scope(
                    dunce::simplified(root),
                    dunce::simplified(requested),
                )
        })
        .max_by_key(|root| root.components().count())
        .cloned()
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
                        loading: None,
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

async fn direct_stream_upgrade(State(api): State<Api>, ws: WebSocketUpgrade) -> Response {
    let Ok(permit) = api.inner.streams.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(256 * 1024)
        .max_frame_size(256 * 1024)
        .max_write_buffer_size(MAX_STREAM_MESSAGE + 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _ = direct_stream(socket, api).await;
        })
}

fn direct_live_observer(
    api: Api,
    root: PathBuf,
    instance: String,
    identity: Arc<()>,
) -> Arc<dyn Fn(&super::direct::live::DirectLiveEvent) + Send + Sync> {
    use super::direct::live::DirectLiveEvent;
    use std::sync::atomic::AtomicU64;
    let observed = AtomicU64::new(0);
    let finished = std::sync::atomic::AtomicBool::new(false);
    let api = api.downgrade();
    Arc::new(move |event| {
        let Some(api) = api.upgrade() else { return };
        let Ok(roots) = api.inner.direct.lock() else {
            return;
        };
        let Some(backend) = roots
            .get(&root)
            .filter(|backend| backend.instance == instance)
        else {
            return;
        };
        let Ok(live) = backend.live.lock() else {
            return;
        };
        if !live.as_ref().is_some_and(|hub| hub.is_observer(&identity)) {
            return;
        }
        let (phase, count, message) = match event {
            DirectLiveEvent::Batch { entries, .. } => {
                if finished.load(Ordering::Acquire) {
                    (
                        RefreshPhase::Complete,
                        observed.load(Ordering::Relaxed),
                        "Direct MFT updated; results remain provisional",
                    )
                } else {
                    let count = observed
                        .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                            Some(current.saturating_add(entries.len() as u64))
                        })
                        .expect("the update always succeeds")
                        .saturating_add(entries.len() as u64);
                    (
                        RefreshPhase::Scanning,
                        count,
                        "Scanning direct MFT; results are provisional",
                    )
                }
            }
            DirectLiveEvent::Finished { .. } => {
                finished.store(true, Ordering::Release);
                (
                    RefreshPhase::Complete,
                    observed.load(Ordering::Relaxed),
                    "Direct MFT traversal finished; results remain provisional",
                )
            }
            DirectLiveEvent::Invalidated { .. } => (
                RefreshPhase::Queued,
                0,
                "Direct MFT view expired; another traversal is needed",
            ),
        };
        let progress = Progress {
            root: root.clone(),
            phase,
            observed: count,
            issues: 0,
            message: Some(message.into()),
            loading: (phase == RefreshPhase::Scanning).then_some(crate::loading::LoadingProgress {
                kind: crate::loading::LoadingKind::Mft,
                completed: count,
                total: None,
            }),
        };
        api.inner.progress.send_modify(|roots| {
            roots.insert(root.clone(), Arc::new(progress));
        });
    })
}

async fn direct_stream(mut socket: WebSocket, api: Api) -> Result<(), StreamError> {
    use super::direct::live::{DirectLiveEvent, DirectLiveHub};
    use tokio::sync::broadcast::error::RecvError;

    // The native path codec preserves non-UTF-8 names and avoids embedding a
    // potentially sensitive root in the WebSocket URL or request logs.
    let request = match timeout(REQUEST_TIMEOUT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => {
            match serde_json::from_str::<super::direct::mft::DirectStreamRequest>(&text) {
                Ok(request) => request,
                Err(_) => return send(&mut socket, Message::Close(None)).await,
            }
        }
        _ => return send(&mut socket, Message::Close(None)).await,
    };
    let backend = api
        .inner
        .direct
        .lock()
        .ok()
        .and_then(|roots| roots.get(&request.root).cloned());
    let Some(backend) = backend.filter(|backend| backend.instance == request.instance) else {
        return send(&mut socket, Message::Close(None)).await;
    };
    if !matches!(
        timeout(REQUEST_TIMEOUT, backend.sender.verify()).await,
        Ok(Ok(()))
    ) {
        return send(&mut socket, Message::Close(None)).await;
    }
    let current = || {
        api.inner
            .direct
            .lock()
            .ok()
            .and_then(|roots| {
                roots
                    .get(&request.root)
                    .map(|root| root.instance == request.instance)
            })
            .unwrap_or(false)
    };
    if !current() {
        return send(&mut socket, Message::Close(None)).await;
    }
    let claimed = {
        let mut reservation = backend
            .reservation
            .lock()
            .map_err(|_| StreamError::Transport)?;
        expire_direct_reservation(&mut reservation, Instant::now());
        let mut live = backend.live.lock().map_err(|_| StreamError::Transport)?;
        if let Some(pending) = reservation.as_ref() {
            if pending.instance.as_deref() != Some(request.instance.as_str())
                || request.restart_ticket.as_deref() != Some(pending.ticket.as_str())
                || live.is_some()
            {
                None
            } else {
                let identity = Arc::new(());
                let observer = direct_live_observer(
                    api.clone(),
                    request.root.clone(),
                    request.instance.clone(),
                    identity.clone(),
                );
                let (mut hub, first, start) = DirectLiveHub::start_paused_observed(
                    backend.sender.clone(),
                    identity,
                    Some(observer),
                );
                if backend.background.load(Ordering::Acquire) {
                    hub.ensure_background_receiver();
                }
                let (_, terminal) = hub.subscribe();
                *live = Some(hub);
                *reservation = None;
                Some((first, terminal, Some(start)))
            }
        } else if request.restart_ticket.is_some() {
            None
        } else {
            if live.as_ref().is_some_and(DirectLiveHub::is_terminal) {
                *live = None;
            }
            if let Some(hub) = live.as_ref() {
                let (receiver, terminal) = hub.subscribe();
                Some((receiver, terminal, None))
            } else {
                let identity = Arc::new(());
                let observer = direct_live_observer(
                    api.clone(),
                    request.root.clone(),
                    request.instance.clone(),
                    identity.clone(),
                );
                let (mut hub, first, start) = DirectLiveHub::start_paused_observed(
                    backend.sender.clone(),
                    identity,
                    Some(observer),
                );
                if backend.background.load(Ordering::Acquire) {
                    hub.ensure_background_receiver();
                }
                let (_, terminal) = hub.subscribe();
                *live = Some(hub);
                Some((first, terminal, Some(start)))
            }
        }
    };
    let Some((mut receiver, terminal, start)) = claimed else {
        return send(&mut socket, Message::Close(None)).await;
    };
    // Subscribing precedes the snapshot: the client buffers these events
    // while it loads pages, deduplicates IDs, and restarts if it sees a gap.
    let initial_status = terminal.borrow().clone();
    if matches!(
        initial_status.as_deref(),
        Some(DirectLiveEvent::Invalidated { .. })
    ) || !current()
    {
        direct_stream_resnapshot(&mut socket, &request.instance).await?;
        return Ok(());
    }
    let ready = serde_json::json!({"type":"ready", "instance":request.instance, "resnapshot":true, "provisional":true, "continuity":backend.sender.startup_status().continuity});
    send(&mut socket, Message::Text(ready.to_string().into())).await?;
    if let Some(start) = start {
        let _ = start.send(());
    }
    let mut pending = match direct_initial_events(&mut receiver, initial_status) {
        Ok(pending) => pending,
        Err(()) => {
            direct_stream_resnapshot(&mut socket, &request.instance).await?;
            return Ok(());
        }
    };
    let mut sent_finished = false;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
    let mut next_ping = Instant::now() + HEARTBEAT;
    loop {
        tokio::select! {
            event = async {
                match pending.pop_front() {
                    Some(event) => Ok(event),
                    None => receiver.recv().await,
                }
            } => match event {
                Ok(event) => {
                    if !current() {
                        direct_stream_resnapshot(&mut socket, &request.instance).await?;
                        return Ok(());
                    }
                    if matches!(event.as_ref(), DirectLiveEvent::Finished { .. }) {
                        if sent_finished { continue; }
                        sent_finished = true;
                    }
                    let terminal = matches!(event.as_ref(), DirectLiveEvent::Invalidated { .. });
                    let Some(frame) = encode_direct_frame(&request.instance, event.as_ref())? else {
                        direct_stream_resnapshot(&mut socket, &request.instance).await?;
                        return Ok(());
                    };
                    send(&mut socket, Message::Text(frame.into())).await?;
                    if terminal { return send(&mut socket, Message::Close(None)).await; }
                }
                Err(RecvError::Lagged(_) | RecvError::Closed) => {
                    direct_stream_resnapshot(&mut socket, &request.instance).await?;
                    return Ok(());
                }
            },
            _ = heartbeat.tick() => {
                if api.stopped() || !current() {
                    direct_stream_resnapshot(&mut socket, &request.instance).await?;
                    return Ok(());
                }
                if Instant::now() >= next_ping {
                    send(&mut socket, Message::Ping(Default::default())).await?;
                    next_ping = Instant::now() + HEARTBEAT;
                }
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Ping(data))) => send(&mut socket, Message::Pong(data)).await?,
                Some(Ok(Message::Pong(_))) => {},
                _ => return Ok(()),
            }
        }
    }
}

// A Finished watch value is published after all batches, but before its
// matching broadcast event. Drain the subscriber's already-queued batches
// first; otherwise a late subscriber can receive Finished before a batch.
fn direct_initial_events(
    receiver: &mut tokio::sync::broadcast::Receiver<Arc<super::direct::live::DirectLiveEvent>>,
    status: Option<Arc<super::direct::live::DirectLiveEvent>>,
) -> Result<std::collections::VecDeque<Arc<super::direct::live::DirectLiveEvent>>, ()> {
    use super::direct::live::DirectLiveEvent;
    use tokio::sync::broadcast::error::TryRecvError;
    let mut pending = std::collections::VecDeque::new();
    let Some(finished) =
        status.filter(|event| matches!(event.as_ref(), DirectLiveEvent::Finished { .. }))
    else {
        return Ok(pending);
    };
    loop {
        match receiver.try_recv() {
            Ok(event) => {
                if matches!((finished.as_ref(), event.as_ref()),
                    (DirectLiveEvent::Finished { sequence: last }, DirectLiveEvent::Batch { sequence, .. }) if sequence > last)
                {
                    pending.push_back(finished);
                    pending.push_back(event);
                    return Ok(pending);
                }
                let terminal = matches!(
                    event.as_ref(),
                    DirectLiveEvent::Finished { .. } | DirectLiveEvent::Invalidated { .. }
                );
                pending.push_back(event);
                if terminal {
                    return Ok(pending);
                }
            }
            Err(TryRecvError::Empty) => {
                pending.push_back(finished);
                return Ok(pending);
            }
            Err(TryRecvError::Lagged(_) | TryRecvError::Closed) => return Err(()),
        }
    }
}

async fn direct_stream_resnapshot(
    socket: &mut WebSocket,
    instance: &str,
) -> Result<(), StreamError> {
    let frame = serde_json::json!({"type":"resnapshot", "instance":instance});
    send(socket, Message::Text(frame.to_string().into())).await?;
    send(socket, Message::Close(None)).await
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
    let instance = api.inner.stream_instance.clone();
    let mut response = ws
        .max_message_size(1024)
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
        });
    let Ok(instance) = axum::http::HeaderValue::from_str(&instance) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    response
        .headers_mut()
        .insert(super::STREAM_INSTANCE_HEADER, instance);
    response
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

/// Encode without constructing a second, fully materialized JSON value.
/// An oversized frame asks the caller to resnapshot rather than disconnecting
/// with a partial frame.
fn encode_direct_frame(
    instance: &str,
    event: &super::direct::live::DirectLiveEvent,
) -> serde_json::Result<Option<String>> {
    #[derive(serde::Serialize)]
    struct DirectFrame<'a> {
        instance: &'a str,
        event: &'a super::direct::live::DirectLiveEvent,
    }
    let mut frame = CommitFrame(Vec::new());
    match serde_json::to_writer(&mut frame, &DirectFrame { instance, event }) {
        Ok(()) => String::from_utf8(frame.0)
            .map(Some)
            .map_err(|error| serde_json::Error::io(io::Error::other(error))),
        Err(error) if error.is_io() => Ok(None),
        Err(error) => Err(error),
    }
}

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
    let mut delivered_previews = BTreeMap::<PathBuf, Arc<PreviewFrame>>::new();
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
                let frames = preview.borrow_and_update().clone();
                for (root, frame) in &frames {
                    if delivered_previews.get(root).is_none_or(|old| !Arc::ptr_eq(old, frame)) {
                        send(&mut socket, Message::Text(frame.json.clone().into())).await?;
                    }
                }
                delivered_previews = frames;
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

    #[tokio::test]
    async fn unobserved_refresh_retains_a_completed_subtree_without_a_root_report() {
        use crate::index::{Change, Update};
        use crate::snapshot::Coverage;
        use std::ops::ControlFlow;

        struct OneRoot(PathBuf);
        impl Refresh for OneRoot {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("child")).unwrap();
        std::fs::write(root.join("child/file"), b"retained").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let child = root.join("child");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let observations = [&root, &child]
            .into_iter()
            .map(|path| Change::Put {
                observation: crate::scan::observe_file(path).unwrap().0,
                coverage: Coverage::Unobserved,
            })
            .collect();
        index
            .commit_revision(&[Update::changes(root.clone(), Revision(0), observations)])
            .unwrap();
        let child_id = index
            .read()
            .unwrap()
            .by_path(&root, &child)
            .unwrap()
            .unwrap()
            .entry
            .id;
        let api = Api::new(index.clone(), Arc::new(OneRoot(root.clone()))).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        assert!(client.snapshot(&child).await.unwrap().snapshot.is_none());
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let file = crate::scan::observe_file(&child.join("file")).unwrap().0;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation: file,
                    coverage: Coverage::Complete,
                }],
            )])
            .unwrap();
        let provisional = client.snapshot(&child).await.unwrap().snapshot.unwrap();
        assert!(provisional.completed_scan.is_none());
        assert!(provisional.entries.iter().all(|entry| entry.stale));
        assert!(
            provisional
                .entries
                .iter()
                .any(|entry| entry.path == child.join("file"))
        );

        let update = index
            .scan_subtree(&root, child_id, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        let read = index.read().unwrap();
        assert!(read.completed_scan(&root).unwrap().is_none());
        assert!(
            read.completed_subtree_scan(&root, child_id)
                .unwrap()
                .is_some()
        );
        let revision = read.root_revision(&root).unwrap();
        drop(read);
        let observation = crate::scan::observe_file(&child).unwrap().0;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation,
                    coverage: Coverage::Unobserved,
                }],
            )])
            .unwrap();
        let data = client.snapshot(&child).await.unwrap().snapshot.unwrap();
        assert!(data.completed_scan.is_none());
        assert!(data.entries.iter().all(|entry| entry.stale));
        assert!(
            data.entries
                .iter()
                .any(|entry| entry.path == child.join("file"))
        );
        assert!(
            data.issues
                .iter()
                .any(|issue| issue.path == child && issue.kind == std::io::ErrorKind::WouldBlock)
        );
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let mut replacement = crate::scan::observe_file(&child).unwrap().0;
        replacement.object.as_mut().unwrap().file ^= 1;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation: replacement,
                    coverage: Coverage::Unobserved,
                }],
            )])
            .unwrap();
        assert!(client.snapshot(&child).await.unwrap().snapshot.is_none());
        api.stop();
    }

    #[tokio::test]
    async fn unobserved_refresh_serves_prior_snapshot_as_explicitly_stale() {
        use crate::index::{Change, Update};
        use crate::snapshot::Coverage;
        use std::ops::ControlFlow;
        struct OneRoot(PathBuf);
        impl Refresh for OneRoot {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("child/grand")).unwrap();
        std::fs::write(root.join("child/file"), b"retained").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let child = root.join("child");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let child_observation = crate::scan::observe_file(&child).unwrap().0;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation: child_observation,
                    coverage: Coverage::Unobserved,
                }],
            )])
            .unwrap();
        assert_eq!(
            index
                .read()
                .unwrap()
                .by_path(&root, &child)
                .unwrap()
                .unwrap()
                .entry
                .coverage,
            Coverage::Unobserved
        );
        let api = Api::new(index.clone(), Arc::new(OneRoot(root.clone()))).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let data = client.snapshot(&child).await.unwrap().snapshot.unwrap();
        assert!(data.completed_scan.is_none());
        assert!(data.entries.iter().all(|entry| entry.stale));
        assert!(
            data.entries
                .iter()
                .any(|entry| entry.path == child.join("file"))
        );
        assert!(
            data.issues
                .iter()
                .any(|issue| issue.path == child && issue.kind == std::io::ErrorKind::WouldBlock)
        );

        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let root_observation = crate::scan::observe_file(&root).unwrap().0;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation: root_observation,
                    coverage: Coverage::Unobserved,
                }],
            )])
            .unwrap();
        let data = client.snapshot(&root).await.unwrap().snapshot.unwrap();
        assert!(data.completed_scan.is_none());
        assert!(data.entries.iter().all(|entry| entry.stale));
        assert!(
            data.issues
                .iter()
                .any(|issue| issue.path == root && issue.kind == std::io::ErrorKind::WouldBlock)
        );
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let mut replacement = crate::scan::observe_file(&root).unwrap().0;
        replacement.object.as_mut().unwrap().file ^= 1;
        let child_observation = crate::scan::observe_file(&child).unwrap().0;
        let file_observation = crate::scan::observe_file(&child.join("file")).unwrap().0;
        let grand_observation = crate::scan::observe_file(&child.join("grand")).unwrap().0;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![
                    Change::Put {
                        observation: replacement,
                        coverage: Coverage::Unobserved,
                    },
                    Change::Put {
                        observation: child_observation,
                        coverage: Coverage::Unobserved,
                    },
                    Change::Put {
                        observation: file_observation,
                        coverage: Coverage::Complete,
                    },
                    Change::Put {
                        observation: grand_observation,
                        coverage: Coverage::Unobserved,
                    },
                ],
            )])
            .unwrap();
        let mut data = client.snapshot(&child).await.unwrap().snapshot.unwrap();
        assert!(data.entries.iter().all(|entry| entry.stale));
        assert!(
            data.issues
                .iter()
                .all(|issue| issue.path.starts_with(&child))
        );
        assert!(data.issues.iter().any(|issue| issue.path == child
            && issue.message == crate::index::ROOT_IDENTITY_UNVERIFIED_ISSUE));
        data.issues.push(crate::snapshot::ScanIssue {
            path: root.clone(),
            kind: std::io::ErrorKind::PermissionDenied,
            message: "private ancestor detail".into(),
        });
        data.issues.push(crate::snapshot::ScanIssue {
            path: child.join("grand-other"),
            kind: std::io::ErrorKind::Other,
            message: "unrelated sibling".into(),
        });
        let snapshot = data.into_snapshot().unwrap();
        let grand = snapshot
            .entries()
            .find(|entry| entry.path == child.join("grand"))
            .unwrap()
            .id;
        let grand_snapshot = snapshot.subtree(grand).unwrap();
        assert!(
            grand_snapshot
                .issues()
                .iter()
                .any(|issue| issue.path == child.join("grand")
                    && issue.message == crate::index::ROOT_IDENTITY_UNVERIFIED_ISSUE)
        );
        assert!(
            grand_snapshot
                .issues()
                .iter()
                .all(|issue| issue.path.starts_with(child.join("grand")))
        );
        assert!(
            !grand_snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == "private ancestor detail"
                    || issue.message == "unrelated sibling")
        );
        api.stop();

        let first = Index::open(temp.path().join("first.sqlite")).unwrap();
        let observation = crate::scan::observe_file(&root).unwrap().0;
        first
            .commit_revision(&[Update::changes(
                root.clone(),
                Revision(0),
                vec![Change::Put {
                    observation,
                    coverage: Coverage::Unobserved,
                }],
            )])
            .unwrap();
        let api = Api::new(first.clone(), Arc::new(OneRoot(root.clone()))).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        assert!(client.snapshot(&root).await.unwrap().snapshot.is_none());
        let revision = first.read().unwrap().root_revision(&root).unwrap();
        let changes = [&child, &child.join("file")]
            .into_iter()
            .map(|path| Change::Put {
                observation: crate::scan::observe_file(path).unwrap().0,
                coverage: Coverage::Complete,
            })
            .collect();
        first
            .commit_revision(&[Update::changes(root.clone(), revision, changes)])
            .unwrap();
        let data = client.snapshot(&root).await.unwrap().snapshot.unwrap();
        assert!(data.completed_scan.is_none());
        assert!(data.entries.iter().all(|entry| entry.stale));
        assert!(
            data.entries
                .iter()
                .any(|entry| entry.path == child.join("file"))
        );
        assert!(
            data.issues
                .iter()
                .any(|issue| issue.path == root && issue.kind == std::io::ErrorKind::WouldBlock)
        );
        api.stop();
    }

    #[tokio::test]
    async fn candidate_session_rejects_replaced_root_until_a_full_scan() {
        use crate::index::{Change, Update};
        use crate::snapshot::Coverage;
        use std::ops::ControlFlow;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        let mut observation = crate::scan::observe_file(&root).unwrap().0;
        observation.object.as_mut().unwrap().file ^= 1;
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::Put {
                    observation,
                    coverage: Coverage::Unobserved,
                }],
            )])
            .unwrap();
        let watermark = index.read().unwrap().watermark();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let error = client
            .candidate_session_start(&crate::api::CandidateSessionStart {
                root,
                watermark,
                rules: crate::api::CandidateRules::default(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, crate::api::Error::Response { status: 422, ref code, .. } if code == "candidate_evidence_unavailable")
        );
        api.stop();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn status_coalesces_equivalent_configured_and_indexed_roots() {
        use std::ops::ControlFlow;
        struct OneRoot(PathBuf);
        impl Refresh for OneRoot {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("root");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("file"), b"data").unwrap();
        let configured = std::fs::canonicalize(&path).unwrap();
        let indexed = dunce::simplified(&configured).to_path_buf();
        assert_ne!(configured, indexed);
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&indexed, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let snapshot = index.read().unwrap().snapshot(&indexed).unwrap().unwrap();
        let api = Api::new(index, Arc::new(OneRoot(configured.clone()))).unwrap();
        for (root, observed) in [(configured.clone(), 0), (indexed.clone(), 3)] {
            api.progress(Progress {
                root,
                phase: super::super::RefreshPhase::Scanning,
                observed,
                issues: 0,
                message: None,
                loading: None,
            });
        }
        let Json(result) = status(State(api.clone())).await.unwrap();
        assert_eq!(result.roots.len(), 1);
        assert_eq!(result.roots[0].root, indexed);
        assert_eq!(result.roots[0].configured, Some(true));
        assert!(result.roots[0].revision.0 > 0);
        assert_eq!(result.progress.len(), 1);
        assert_eq!(result.progress[0].root, configured);
        assert_eq!(result.progress[0].observed, 3);
        api.preview(crate::daemon::Preview::Snapshot {
            generation: 1,
            base: Revision(1),
            root: indexed.clone(),
            snapshot: snapshot.clone(),
        });
        api.progress(Progress {
            root: configured.clone(),
            phase: super::super::RefreshPhase::Complete,
            observed: 3,
            issues: 0,
            message: None,
            loading: None,
        });
        assert!(api.inner.preview.borrow().get(&indexed).unwrap().terminal);
        api.preview(crate::daemon::Preview::Snapshot {
            generation: 1,
            base: Revision(1),
            root: configured.clone(),
            snapshot,
        });
        assert_eq!(api.inner.preview.borrow().len(), 1);
        assert!(api.inner.preview.borrow().get(&indexed).unwrap().terminal);
        api.clear_bridged_progress(std::slice::from_ref(&indexed));
        let Json(result) = status(State(api)).await.unwrap();
        assert!(result.progress.is_empty());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn reconciliation_maps_equivalent_root_and_path_without_widening_scope() {
        struct RecordingRefresh {
            root: PathBuf,
            calls: std::sync::Mutex<Vec<(PathBuf, Option<PathBuf>)>>,
        }
        impl Refresh for RecordingRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
            fn reconcile(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> bool {
                self.calls.lock().unwrap().push((root.to_owned(), None));
                let _ = completion.send(Ok(()));
                true
            }
            fn reconcile_path(
                &self,
                root: &Path,
                path: &Path,
                completion: crate::api::ReconcileCompletion,
            ) -> bool {
                self.calls
                    .lock()
                    .unwrap()
                    .push((root.to_owned(), Some(path.to_owned())));
                let _ = completion.send(Ok(()));
                true
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap().join("root");
        let alias = dunce::simplified(&root).to_owned();
        assert_ne!(root, alias);
        let refresh = Arc::new(RecordingRefresh {
            root: root.clone(),
            calls: std::sync::Mutex::default(),
        });
        let api = Api::new(
            Index::open(temp.path().join("db")).unwrap(),
            refresh.clone(),
        )
        .unwrap();
        let Json(reply) = reconcile(
            State(api.clone()),
            Ok(Json(ReconcileRequest {
                root: alias.clone(),
                path: None,
            })),
        )
        .await
        .unwrap();
        assert!(matches!(reply, ReconcileReply::Complete));
        let Json(reply) = reconcile(
            State(api.clone()),
            Ok(Json(ReconcileRequest {
                root: alias.clone(),
                path: Some(alias.join("child")),
            })),
        )
        .await
        .unwrap();
        assert!(matches!(reply, ReconcileReply::Complete));
        assert!(matches!(
            reconcile(
                State(api.clone()),
                Ok(Json(ReconcileRequest {
                    root: alias.clone(),
                    path: Some(alias.join("..").join("outside"))
                }))
            )
            .await,
            Err(Failure::RefreshScope)
        ));
        assert!(matches!(
            reconcile(
                State(api),
                Ok(Json(ReconcileRequest {
                    root: alias.clone(),
                    path: Some(alias.parent().unwrap().join("outside"))
                }))
            )
            .await,
            Err(Failure::RefreshScope)
        ));
        assert_eq!(
            *refresh.calls.lock().unwrap(),
            vec![
                (root.clone(), None),
                (root.clone(), Some(root.join("child")))
            ]
        );
    }

    #[tokio::test]
    async fn retiring_a_root_forces_live_clients_to_resnapshot_surviving_roots() {
        use std::ops::ControlFlow;
        let temp = tempfile::tempdir().unwrap();
        let retired = temp.path().join("retired");
        let retained = temp.path().join("retained");
        std::fs::create_dir(&retired).unwrap();
        std::fs::create_dir(&retained).unwrap();
        std::fs::write(retired.join("old"), b"old").unwrap();
        std::fs::write(retained.join("keep"), b"keep").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let first = index.scan(&retired, |_| ControlFlow::Continue(())).unwrap();
        let second = index
            .scan(&retained, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[first, second]).unwrap();
        let read = index.read().unwrap();
        let before = read.watermark();
        let expected = read.root_revision(&retired).unwrap();
        drop(read);
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let mut stream = client.subscribe(before).await.unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            StreamEvent::Ready { .. }
        ));
        let reset = index.retire_root(&retired, expected).unwrap();
        api.publish_revisions(&[reset]).unwrap();
        // Subscriptions also send an initial progress frame. It can race with
        // the retirement publication and is unrelated to the required reset.
        let event = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match stream.recv().await.unwrap() {
                    StreamEvent::Progress { .. } => continue,
                    event => break event,
                }
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(event, StreamEvent::Resnapshot { watermark, reason: Gap::Missing } if watermark == reset),
            "unexpected event after retiring a root: {event:?}"
        );
        let snapshot = client.snapshot(&retained).await.unwrap().snapshot.unwrap();
        assert!(
            snapshot
                .entries
                .iter()
                .any(|entry| entry.path == retained.join("keep"))
        );
    }

    #[test]
    fn direct_stream_reservation_expires_only_after_source_is_ready() {
        let now = Instant::now();
        let mut pending = Some(DirectStreamReservation {
            ticket: "ticket".into(),
            bridge: false,
            instance: None,
            expires: None,
        });
        expire_direct_reservation(&mut pending, now + Duration::from_secs(120));
        assert!(pending.is_some());
        let ready = pending.as_mut().unwrap();
        ready.instance = Some("instance".into());
        ready.expires = Some(now + DIRECT_RESERVATION_TIME);
        expire_direct_reservation(
            &mut pending,
            now + DIRECT_RESERVATION_TIME - Duration::from_millis(1),
        );
        assert!(pending.is_some());
        expire_direct_reservation(&mut pending, now + DIRECT_RESERVATION_TIME);
        assert!(pending.is_none());
    }

    #[test]
    fn direct_frame_encoding_preserves_wire_format_and_rejects_oversize() {
        use super::super::direct::live::DirectLiveEvent;
        let event = DirectLiveEvent::Finished { sequence: 42 };
        let actual = encode_direct_frame("instance", &event).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&actual).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"instance":"instance", "event":event})
        );
        assert!(
            encode_direct_frame(&"x".repeat(MAX_STREAM_MESSAGE), &event)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn direct_late_join_places_completion_before_later_batches() {
        use super::super::direct::live::DirectLiveEvent;
        let (sender, mut receiver) = tokio::sync::broadcast::channel(4);
        sender
            .send(Arc::new(DirectLiveEvent::Batch {
                sequence: 6,
                entries: Vec::new(),
                directories: Vec::new(),
            }))
            .unwrap();
        let finished = Arc::new(DirectLiveEvent::Finished { sequence: 5 });
        let mut pending = direct_initial_events(&mut receiver, Some(finished)).unwrap();
        assert!(matches!(
            pending.pop_front().unwrap().as_ref(),
            DirectLiveEvent::Finished { sequence: 5 }
        ));
        assert!(matches!(
            pending.pop_front().unwrap().as_ref(),
            DirectLiveEvent::Batch { sequence: 6, .. }
        ));
    }

    #[test]
    fn direct_late_join_drains_batches_before_finished_and_rejects_lag() {
        use super::super::direct::live::DirectLiveEvent;
        let (sender, mut receiver) = tokio::sync::broadcast::channel(2);
        sender
            .send(Arc::new(DirectLiveEvent::Batch {
                sequence: 1,
                entries: Vec::new(),
                directories: Vec::new(),
            }))
            .unwrap();
        let finished = Arc::new(DirectLiveEvent::Finished { sequence: 1 });
        let mut events = direct_initial_events(&mut receiver, Some(finished.clone())).unwrap();
        assert!(matches!(
            events.pop_front().as_deref(),
            Some(DirectLiveEvent::Batch { sequence: 1, .. })
        ));
        assert!(matches!(
            events.pop_front().as_deref(),
            Some(DirectLiveEvent::Finished { sequence: 1 })
        ));
        assert!(events.is_empty());
        let mut late = sender.subscribe();
        let mut events = direct_initial_events(&mut late, Some(finished)).unwrap();
        assert!(matches!(
            events.pop_front().as_deref(),
            Some(DirectLiveEvent::Finished { sequence: 1 })
        ));
        for sequence in 2..=4 {
            sender
                .send(Arc::new(DirectLiveEvent::Batch {
                    sequence,
                    entries: Vec::new(),
                    directories: Vec::new(),
                }))
                .unwrap();
        }
        assert!(
            direct_initial_events(
                &mut receiver,
                Some(Arc::new(DirectLiveEvent::Finished { sequence: 4 }))
            )
            .is_err()
        );
    }

    #[test]
    fn managed_walk_fallback_survives_progress_and_clears_for_direct_backend() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let other = temp.path().join("other");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let progress = |root: PathBuf| Progress {
            root,
            phase: RefreshPhase::Complete,
            observed: 1,
            issues: 0,
            message: None,
            loading: None,
        };
        let token = api.begin_managed_classification(&root).unwrap();
        api.admit_managed_walk(&token, &root, || Ok(true)).unwrap();
        api.progress(progress(root.clone()));
        api.progress(progress(other.clone()));
        {
            let values = api.inner.progress.borrow();
            assert_eq!(
                values[&root].message.as_deref(),
                Some("Backend: walk; direct MFT unavailable")
            );
            assert_eq!(values[&other].message, None);
        }
        let (sender, _requests) = super::super::direct::mft::direct_request_channel(1).unwrap();
        assert_eq!(
            api.attach_direct(root.clone(), sender).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn stale_managed_selection_cannot_publish_attach_or_admit_walk() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let old = api.begin_managed_classification(&root).unwrap();
        let current = api.begin_managed_classification(&root).unwrap();
        let progress = Progress {
            root: root.clone(),
            phase: RefreshPhase::Queued,
            observed: 0,
            issues: 0,
            message: Some("obsolete".into()),
            loading: None,
        };
        assert!(!api.managed_progress(&old, progress));
        assert!(!api.inner.progress.borrow().contains_key(&root));
        let called = std::cell::Cell::new(false);
        assert!(
            api.admit_managed_walk(&old, &root, || {
                called.set(true);
                Ok(true)
            })
            .is_err()
        );
        assert!(!called.get());
        let (stale, _stale_requests) =
            super::super::direct::mft::direct_request_channel(1).unwrap();
        assert!(
            api.attach_managed_direct(root.clone(), stale, &old)
                .is_err()
        );
        let (sender, _requests) = super::super::direct::mft::direct_request_channel(1).unwrap();
        let instance = api
            .attach_managed_direct(root.clone(), sender, &current)
            .unwrap();
        assert!(
            api.admit_managed_walk(&old, &root, || {
                called.set(true);
                Ok(true)
            })
            .is_err()
        );
        assert!(!called.get());
        assert!(api.detach_direct_instance(&root, &instance).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn direct_attachment_rejects_a_verbatim_alias_of_an_existing_root() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap().join("root");
        let wide: Vec<_> = root.as_os_str().encode_wide().collect();
        let unc = wide.starts_with(&[u16::from(b'\\'), u16::from(b'\\')]);
        let mut alias: Vec<_> = if unc { r"\\?\UNC\" } else { r"\\?\" }
            .encode_utf16()
            .collect();
        alias.extend_from_slice(if unc { &wide[2..] } else { &wide });
        let alias = PathBuf::from(std::ffi::OsString::from_wide(&alias));
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let (first, _first_requests) =
            super::super::direct::mft::direct_request_channel(1).unwrap();
        api.attach_direct(root, first).unwrap();
        let (second, _second_requests) =
            super::super::direct::mft::direct_request_channel(1).unwrap();
        assert_eq!(
            api.attach_direct(alias, second).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn walk_completion_cannot_be_overwritten_by_admission_status() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let token = api.begin_managed_classification(&root).unwrap();
        let worker_api = api.clone();
        let worker_root = root.clone();
        let (started, ready) = std::sync::mpsc::channel();
        let mut worker = None;
        api.admit_managed_walk(&token, &root, || {
            worker = Some(std::thread::spawn(move || {
                started.send(()).unwrap();
                worker_api.progress(Progress {
                    root: worker_root,
                    phase: RefreshPhase::Complete,
                    observed: 1,
                    issues: 0,
                    message: None,
                    loading: None,
                });
            }));
            ready.recv().unwrap();
            Ok(true)
        })
        .unwrap();
        worker.unwrap().join().unwrap();
        let progress = api.inner.progress.borrow();
        assert_eq!(progress[&root].phase, RefreshPhase::Complete);
        assert_eq!(
            progress[&root].message.as_deref(),
            Some(WALK_FALLBACK_STATUS)
        );
    }

    #[test]
    fn existing_walk_keeps_its_progress_when_selected_as_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        api.progress(Progress {
            root: root.clone(),
            phase: RefreshPhase::Complete,
            observed: 42,
            issues: 1,
            message: Some("prior issue".into()),
            loading: None,
        });
        let token = api.begin_managed_classification(&root).unwrap();
        assert!(!api.admit_managed_walk(&token, &root, || Ok(false)).unwrap());
        let progress = api.inner.progress.borrow();
        assert_eq!(progress[&root].phase, RefreshPhase::Complete);
        assert_eq!(progress[&root].observed, 42);
        assert_eq!(progress[&root].issues, 1);
        assert_eq!(
            progress[&root].message.as_deref(),
            Some("prior issue. Backend: walk; direct MFT unavailable")
        );
    }

    #[test]
    fn busy_walk_admission_is_distinct_from_obsolete_selection() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let token = api.begin_managed_classification(&root).unwrap();
        let error = api
            .admit_managed_walk(&token, &root, || {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(
            !error
                .get_ref()
                .is_some_and(|source| source.is::<StaleManagedBackend>())
        );
        let replacement = api.begin_managed_classification(&root).unwrap();
        let stale = api
            .admit_managed_walk(&token, &root, || Ok(true))
            .unwrap_err();
        assert!(
            stale
                .get_ref()
                .is_some_and(|source| source.is::<StaleManagedBackend>())
        );
        api.admit_managed_walk(&replacement, &root, || Ok(true))
            .unwrap();
    }

    #[test]
    fn bridge_restart_reservation_is_cancelled_or_fenced_to_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let (first, _requests) = super::super::direct::mft::direct_request_channel(1).unwrap();
        let first_id = api.attach_direct(root.clone(), first).unwrap();
        let pending = api.reserve_bridge_direct(&root, &first_id).unwrap();
        assert!(api.reserve_bridge_direct(&root, &first_id).is_err());
        drop(pending);
        let mut pending = api.reserve_bridge_direct(&root, &first_id).unwrap();
        let (second, _requests) = super::super::direct::mft::direct_request_channel(1).unwrap();
        let second_id = api.replace_direct(&root, &first_id, second).unwrap();
        assert!(pending.mark_ready(&first_id).is_err());
        pending.mark_ready(&second_id).unwrap();
        drop(pending);
        let roots = api.inner.direct.lock().unwrap();
        let reservation = roots.get(&root).unwrap().reservation.lock().unwrap();
        assert!(reservation.as_ref().is_some_and(|pending| pending.bridge
            && pending.instance.as_deref() == Some(second_id.as_str())
            && pending.expires.is_some()));
    }

    #[tokio::test]
    async fn bridge_claim_subscribes_before_reserved_traversal_starts() {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicUsize, Ordering},
        };
        struct Source {
            scans: Arc<AtomicUsize>,
            sent: bool,
            update: bool,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                Ok(())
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
                self.scans.fetch_add(1, Ordering::AcqRel);
                if self.sent {
                    Ok(None)
                } else {
                    self.sent = true;
                    Ok(Some(Vec::new()))
                }
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                if self.update {
                    return Ok(Vec::new());
                }
                self.update = true;
                Ok(vec![DirectoryProgress {
                    id: crate::snapshot::EntryId(1),
                    descendants: crate::snapshot::Counts {
                        files: 1,
                        directories: 0,
                    },
                    subtree_bytes: crate::snapshot::ByteSizes {
                        apparent: crate::snapshot::Bytes::Partial(1),
                        allocated: crate::snapshot::Bytes::Unknown,
                    },
                }])
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let (old, _requests) = mft::direct_request_channel(1).unwrap();
        let first = api.attach_direct(root.clone(), old).unwrap();
        let mut reservation = api.reserve_bridge_direct(&root, &first).unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        let worker_scans = scans.clone();
        let (sender, worker) = mft::spawn_direct_worker(2, move |requests| {
            mft::serve_direct_requests(
                &mut Source {
                    scans: worker_scans,
                    sent: false,
                    update: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let second = api.replace_direct(&root, &first, sender).unwrap();
        reservation.mark_ready(&second).unwrap();
        drop(reservation);
        assert!(!api.start_background_direct(&root, &second).unwrap());
        assert_eq!(scans.load(Ordering::Acquire), 0);
        let mut feed = api.bridge_direct_feed(&root, &second).unwrap().unwrap();
        let first = timeout(Duration::from_secs(3), feed.next())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(first.as_ref(), super::super::direct::live::DirectLiveEvent::Batch { sequence: 1, directories, .. } if directories.len() == 1)
        );
        assert!(scans.load(Ordering::Acquire) > 0);
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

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
    fn bridge_direct_registry_tracks_the_registered_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (sender, _requests) = super::super::direct::mft::direct_request_channel(2).unwrap();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let advertised = api.bridge_direct_roots().unwrap();
        assert_eq!(advertised.len(), 1);
        assert_eq!(advertised[0].root, root);
        assert_eq!(advertised[0].instance, instance);
        assert_eq!(api.bridge_direct_source(&root).unwrap().instance, instance);
        assert!(api.detach_direct_instance(&root, &instance).unwrap());
        assert!(api.bridge_direct_roots().unwrap().is_empty());
        assert!(api.bridge_direct_source(&root).is_none());
    }

    #[tokio::test]
    async fn paged_preview_api_is_fenced_by_instance_and_clear() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = Index::open(temp.path().join("committed.sqlite")).unwrap();
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let mut builder = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let observed = crate::scan::Observation {
            path: root.clone(),
            kind: crate::snapshot::EntryKind::Directory,
            object: None,
            links: None,
            bytes: crate::snapshot::ByteSizes {
                apparent: crate::snapshot::Bytes::Known(0),
                allocated: crate::snapshot::Bytes::Known(0),
            },
            observed_at: std::time::SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        builder
            .accept(crate::scan::ScanEvent::Observed(&observed))
            .unwrap();
        for number in 0..513 {
            let mut child = observed.clone();
            child.path = root.join(format!("sibling-{number:04}"));
            builder
                .accept(crate::scan::ScanEvent::Observed(&child))
                .unwrap();
        }
        let mut child = observed.clone();
        child.path = root.join("selected");
        builder
            .accept(crate::scan::ScanEvent::Observed(&child))
            .unwrap();
        child.path = child.path.join("nested");
        builder
            .accept(crate::scan::ScanEvent::Observed(&child))
            .unwrap();
        let handle = builder.publish(4, Revision(0)).unwrap();
        let mut request = super::super::PreviewDirectoryRequest {
            instance: api.inner.force_instance.clone(),
            root: root.clone(),
            generation: 4,
            epoch: handle.epoch,
            revision: handle.revision,
            directory: None,
            after: None,
            before: None,
            limit: 2,
        };
        api.preview(crate::daemon::Preview::Paged(handle));
        let client = super::super::Client::in_process(api.clone());
        let page = client.preview_directory(&request).await.unwrap();
        assert_eq!(page.page.directory.entry.path, root);
        assert_eq!(page.ancestors.len(), 1);
        let scope = root.join("selected").join("nested");
        let (scoped_request, scoped_page) = super::super::forced_refresh::scoped_preview_page(
            &client,
            request.clone(),
            Some(&scope),
        )
        .await;
        let scoped_page = scoped_page.unwrap().unwrap();
        assert_eq!(scoped_page.page.directory.entry.path, scope);
        assert!(super::super::bridge::proxy::valid_preview_page(
            &scoped_request,
            &scoped_page
        ));
        assert!(
            client
                .resolve_preview_scope(&request, &scope, 1)
                .await
                .is_err()
        );
        let resolved = client
            .resolve_preview_scope(&request, &scope, 4)
            .await
            .unwrap()
            .unwrap();
        let mut scoped_request = request.clone();
        scoped_request.directory = Some(resolved);
        assert_eq!(
            client
                .preview_directory(&scoped_request)
                .await
                .unwrap()
                .page
                .directory
                .entry
                .path,
            scope
        );
        assert!(
            client
                .resolve_preview_scope(&request, &root.join("not-observed"), 4)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .resolve_preview_scope(&request, &root.join("..").join("outside"), 4)
                .await
                .is_err()
        );
        request.instance = "different".into();
        assert!(client.preview_directory(&request).await.is_err());
        request.instance = api.inner.force_instance.clone();
        api.preview(crate::daemon::Preview::Clear { generation: 4 });
        assert!(client.preview_directory(&request).await.is_err());
        assert!(
            client
                .resolve_preview_scope(&request, &scope, 4)
                .await
                .is_err()
        );
        assert_eq!(index.read().unwrap().watermark(), Revision(0));
    }

    #[tokio::test]
    async fn committed_scope_resolution_is_watermark_fenced() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("selected/nested")).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();
        let watermark = index.read().unwrap().watermark();
        let client = super::super::Client::in_process(Api::new(index, Arc::new(NoRoots)).unwrap());
        let scope = root.join("selected/nested");
        let id = client
            .resolve_directory_scope(&root, &scope, watermark, 3)
            .await
            .unwrap()
            .unwrap();
        let page = client
            .directory(&super::super::DirectoryRequest {
                root: root.clone(),
                directory: Some(id),
                after: None,
                before: None,
                limit: 1,
                watermark: Some(watermark),
            })
            .await
            .unwrap();
        assert_eq!(page.directory.entry.path, scope);
        assert!(
            client
                .resolve_directory_scope(&root, &scope, watermark, 1)
                .await
                .is_err()
        );
        assert!(
            client
                .resolve_directory_scope(&root, &root.join("missing"), watermark, 2)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .resolve_directory_scope(&root, &scope, Revision(watermark.0 + 1), 3)
                .await
                .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    async fn direct_root_reports_startup_progress_without_waiting_for_pages() {
        use crate::api::direct::{self, mft::DirectStartupPhase};
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (sender, worker) = direct::mft::spawn_pinned_scoped_mft(
            root.clone(),
            || Err(io::Error::other("checkpoint must not be needed")),
            128,
            1,
            1,
            Duration::from_secs(60),
        )
        .unwrap();
        api.attach_direct(root.clone(), sender.clone()).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let roots = client.direct_mft_roots().await.unwrap();
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].startup.phase, DirectStartupPhase::Starting);
            if roots[0].startup.entries_inspected > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "startup progress missing"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            matches!(client.resolve_direct_mft_directory(&root, 10).await, Err(crate::api::Error::DirectStarting { entries_inspected }) if entries_inspected > 0)
        );
        use crate::loading::{LoadingKind, LoadingSource, LoadingTracker};
        let tracker = LoadingTracker::new(LoadingKind::RemoteIndex);
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let wait = client.wait_for_direct_mft_directory(&root, 10, &tracker, || {
            cancelled.load(std::sync::atomic::Ordering::Acquire)
        });
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        };
        let (result, ()) = tokio::join!(wait, cancel);
        assert!(matches!(result, Err(crate::api::Error::Cancelled)));
        let progress = tracker.progress();
        assert_eq!(progress.kind, LoadingKind::RemoteMftRoot);
        assert!(progress.completed > 0);
        assert_eq!(progress.total, None);
        assert!(api.detach_direct(&root).unwrap());
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    async fn direct_loading_reports_progress_and_finishes_when_fixture_is_ready() {
        use crate::api::direct::{self, mft::Checkpoint};
        use crate::loading::{LoadingKind, LoadingSource, LoadingTracker};
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        // The fixture-only checkpoint is not a live-volume continuity proof.
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: direct::mft::DirectContinuity::Fenced,
        };
        let (sender, worker) = direct::mft::spawn_pinned_scoped_mft(
            root.clone(),
            move || Ok(checkpoint.clone()),
            128,
            1,
            1,
            Duration::from_millis(50),
        )
        .unwrap();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let tracker = LoadingTracker::new(LoadingKind::RemoteIndex);
        let handle = tokio::time::timeout(
            Duration::from_secs(10),
            client.wait_for_direct_mft_directory(&root, 10, &tracker, || false),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(handle.root, root);
        assert_eq!(tracker.progress().kind, LoadingKind::RemoteMftRoot);
        assert_eq!(tracker.progress().total, None);
        use crate::api::source::{DirectMftPageSource, IncrementalDirectorySource};
        let mut pages = DirectMftPageSource::new(client.clone(), handle, 1).unwrap();
        let mut names = Vec::new();
        let mut subdirectory = None;
        let mut previous_page = None;
        loop {
            let page = tokio::time::timeout(Duration::from_secs(10), pages.next_snapshot())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let now = std::time::Instant::now();
            if let Some(previous) = previous_page {
                assert!(now.duration_since(previous) >= Duration::from_millis(450));
            }
            previous_page = Some(now);
            if let Some(snapshot) = page.snapshot {
                assert_eq!(snapshot.root().coverage, crate::snapshot::Coverage::Partial);
                subdirectory = snapshot
                    .entries()
                    .find(|entry| entry.path.file_name().is_some_and(|name| name == "sub"))
                    .map(|entry| entry.id);
                names = snapshot
                    .entries()
                    .filter(|entry| entry.parent.is_some())
                    .filter_map(|entry| entry.path.file_name().map(|name| name.to_owned()))
                    .collect();
            }
            if !page.has_more {
                break;
            }
        }
        assert!(names.iter().any(|name| name == "hello.txt"));
        assert!(names.iter().any(|name| name == "sub"));
        assert!(pages.next_snapshot().await.unwrap().is_none());
        let mut nested = pages.open_child(subdirectory.unwrap()).unwrap();
        let mut nested_names = Vec::new();
        loop {
            let page = tokio::time::timeout(Duration::from_secs(10), nested.next_snapshot())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Some(snapshot) = page.snapshot {
                assert_eq!(snapshot.root().path, root);
                nested_names = snapshot
                    .entries()
                    .filter(|entry| entry.parent == Some(nested.directory_id()))
                    .filter_map(|entry| entry.path.file_name().map(|name| name.to_owned()))
                    .collect();
            }
            if !page.has_more {
                break;
            }
        }
        assert!(nested_names.iter().any(|name| name == "hardlink.txt"));
        assert_eq!(
            nested.open_parent().unwrap().unwrap().directory_id(),
            crate::snapshot::EntryId(1)
        );
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelled_direct_page_source_requires_a_restart() {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use crate::api::source::{DirectMftPageSource, IncrementalDirectorySource};
        use std::ops::ControlFlow;
        struct Blocking;
        impl DirectQuery for Blocking {
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                while cancelled().is_continue() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(io::Error::from(io::ErrorKind::Interrupted))
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (sender, worker) = mft::spawn_direct_worker(2, move |requests| {
            mft::serve_direct_requests(&mut Blocking, requests);
            Ok(())
        })
        .unwrap();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let handle = client
            .resolve_direct_mft_directory(&root, 1)
            .await
            .unwrap()
            .unwrap();
        let mut source = DirectMftPageSource::new(client, handle, 1).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), source.next_snapshot())
                .await
                .is_err()
        );
        assert!(
            matches!(source.next_snapshot().await, Err(crate::api::Error::Protocol(message)) if message.contains("restarted"))
        );
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn direct_pager_retries_busy_without_losing_its_cursor_and_can_be_cancelled() {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct Source {
            busy: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }
        impl DirectQuery for Source {
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.busy.load(Ordering::SeqCst) {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    Ok(QueryPage {
                        entries: Vec::new(),
                        next: None,
                    })
                }
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                Ok(None)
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
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let busy = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let (sender, worker) = mft::spawn_direct_worker(2, {
            let busy = busy.clone();
            let calls = calls.clone();
            move |requests| {
                mft::serve_direct_requests(&mut Source { busy, calls }, requests);
                Ok(())
            }
        })
        .unwrap();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let mut pager =
            crate::api::DirectDirectoryPager::new(root.clone(), None, None, 10).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), pager.next_page(&client))
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        busy.store(false, Ordering::SeqCst);
        assert!(pager.next_page(&client).await.unwrap().is_some());
        let mut pager =
            crate::api::DirectDirectoryPager::new(root.clone(), None, None, 10).unwrap();
        busy.store(true, Ordering::SeqCst);
        let release = busy.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            release.store(false, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        assert!(pager.next_page(&client).await.unwrap().is_some());
        assert!(started.elapsed() >= Duration::from_millis(450));
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn direct_pager_throttles_empty_continuations() {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::ops::ControlFlow;
        struct Pending;
        impl DirectQuery for Pending {
            fn page(
                &mut self,
                _: u64,
                cursor: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                Ok(QueryPage {
                    entries: Vec::new(),
                    next: cursor.is_none().then(|| "a".repeat(48)),
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (sender, worker) = mft::spawn_direct_worker(2, move |requests| {
            mft::serve_direct_requests(&mut Pending, requests);
            Ok(())
        })
        .unwrap();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let mut pager =
            crate::api::DirectDirectoryPager::new(root.clone(), None, None, 10).unwrap();
        assert!(
            pager
                .next_page(&client)
                .await
                .unwrap()
                .unwrap()
                .entries
                .is_empty()
        );
        let start = std::time::Instant::now();
        assert!(
            pager
                .next_page(&client)
                .await
                .unwrap()
                .unwrap()
                .entries
                .is_empty()
        );
        assert!(start.elapsed() >= std::time::Duration::from_millis(45));
        assert!(pager.next_page(&client).await.unwrap().is_none());
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn background_direct_hub_does_not_keep_api_alive() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let (sender, requests) = super::super::direct::mft::direct_request_channel(2).unwrap();
        let instance = api.attach_direct(root.clone(), sender.clone()).unwrap();
        api.start_background_direct(&root, &instance).unwrap();
        let weak = api.downgrade();
        drop(api);
        assert!(weak.upgrade().is_none());
        sender.shutdown();
        drop(requests);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn managed_refresh_continues_after_requesting_client_disconnects() {
        managed_refresh_continues_after_disconnect(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn service_adopts_in_progress_direct_traversal() {
        managed_refresh_continues_after_disconnect(false).await;
    }

    async fn managed_refresh_continues_after_disconnect(managed_before_claim: bool) {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::{ops::ControlFlow, sync::atomic::AtomicBool};

        struct Source {
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                Ok(())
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
                self.entered.store(true, Ordering::Release);
                if self.release.load(Ordering::Acquire) {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::WouldBlock.into())
                }
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let (old, _requests) = mft::direct_request_channel(2).unwrap();
        let first = api.attach_direct(root.clone(), old).unwrap();
        let reservation = api
            .inner
            .direct
            .lock()
            .unwrap()
            .get(&root)
            .unwrap()
            .reservation
            .clone();
        let ticket = mft::DirectRestartTicket { id: "a".repeat(32) };
        *reservation.lock().unwrap() = Some(DirectStreamReservation {
            ticket: ticket.id.clone(),
            bridge: false,
            instance: None,
            expires: None,
        });
        if managed_before_claim {
            assert!(!api.start_background_direct(&root, &first).unwrap());
        }
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let (sender, worker) = mft::spawn_direct_worker(2, {
            let entered = entered.clone();
            let release = release.clone();
            move |requests| {
                mft::serve_direct_requests(&mut Source { entered, release }, requests);
                Ok(())
            }
        })
        .unwrap();
        let replacement = api.replace_direct(&root, &first, sender).unwrap();
        {
            let mut pending = reservation.lock().unwrap();
            let pending = pending.as_mut().unwrap();
            pending.instance = Some(replacement.clone());
            pending.expires = Some(Instant::now() + Duration::from_secs(5));
        }
        let client = crate::api::Client::in_process(api.clone());
        let stream = client
            .subscribe_restarted_direct_mft(&root, &replacement, &ticket)
            .await
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if !managed_before_claim {
            // A subscriber won the startup race. The service must adopt its
            // existing hub instead of leaving it tied to that subscriber.
            assert!(api.start_background_direct(&root, &replacement).unwrap());
            assert!(api.start_background_direct(&root, &replacement).unwrap());
        }
        let receiver_count = || {
            let roots = api.inner.direct.lock().unwrap();
            let backend = roots.get(&root).unwrap();
            assert_eq!(backend.instance, replacement);
            let live = backend.live.lock().unwrap();
            live.as_ref().unwrap().receiver_count()
        };
        assert_eq!(receiver_count(), 2, "background and requesting client");
        drop(stream);
        timeout(Duration::from_secs(3), async {
            while receiver_count() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("server did not release the disconnected client receiver");
        release.store(true, Ordering::Release);
        timeout(Duration::from_secs(3), async {
            loop {
                if client
                    .status()
                    .await
                    .unwrap()
                    .progress
                    .iter()
                    .any(|item| item.root == root && item.phase == RefreshPhase::Complete)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn combined_service_starts_one_background_direct_traversal() {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicUsize, Ordering},
        };
        struct Source(Arc<AtomicUsize>, PathBuf);
        fn child(root: &std::path::Path) -> crate::index::IndexedEntry {
            mft::ObservedLink {
                id: 2,
                parent_id: 1,
                link: mft::LinkIdentity {
                    parent: 1,
                    reference: 2,
                    name: "child".into(),
                },
                observation: crate::scan::Observation {
                    path: root.join("child"),
                    kind: crate::snapshot::EntryKind::Directory,
                    object: None,
                    links: None,
                    bytes: crate::snapshot::ByteSizes {
                        apparent: crate::snapshot::Bytes::Unknown,
                        allocated: crate::snapshot::Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                },
            }
            .into_provisional_indexed()
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                id: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                Ok(QueryPage {
                    entries: if id == 1 {
                        vec![child(&self.1)]
                    } else {
                        Vec::new()
                    },
                    next: None,
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Some(vec![child(&self.1)]))
                } else {
                    Ok(None)
                }
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let api = Api::new(
            Index::open(temp.path().join("index.sqlite")).unwrap(),
            Arc::new(NoRoots),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let source_calls = calls.clone();
        let source_root = root.clone();
        let (sender, worker) = mft::spawn_direct_worker(2, move |requests| {
            mft::serve_direct_requests(&mut Source(source_calls, source_root), requests);
            Ok(())
        })
        .unwrap();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let reservation = api
            .inner
            .direct
            .lock()
            .unwrap()
            .get(&root)
            .unwrap()
            .reservation
            .clone();
        *reservation.lock().unwrap() = Some(DirectStreamReservation {
            ticket: "test".into(),
            bridge: false,
            instance: None,
            expires: None,
        });
        assert!(!api.start_background_direct(&root, &instance).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        {
            let mut pending = reservation.lock().unwrap();
            let pending = pending.as_mut().unwrap();
            pending.instance = Some(instance.clone());
            pending.expires = Some(Instant::now() - Duration::from_secs(1));
        }
        assert!(api.start_background_direct(&root, &instance).unwrap());
        assert!(api.start_background_direct(&root, &instance).unwrap());
        let client = crate::api::Client::in_process(api.clone());
        timeout(Duration::from_secs(3), async {
            loop {
                let status = client.status().await.unwrap();
                if status
                    .progress
                    .iter()
                    .any(|item| item.root == root && item.phase == RefreshPhase::Complete)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            api.bridge_direct_feed(&root, "old-instance")
                .unwrap()
                .is_none()
        );
        let mut feed = api.bridge_direct_feed(&root, &instance).unwrap().unwrap();
        assert!(matches!(
            feed.next().await.unwrap().as_ref(),
            super::super::direct::live::DirectLiveEvent::Finished { .. }
        ));
        let listener = crate::api::ListenerConfig {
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
        let client = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut late = client.subscribe_direct_mft(&root, &instance).await.unwrap();
        assert!(matches!(
            late.recv().await.unwrap(),
            super::super::direct::live::DirectLiveEvent::Finished { .. }
        ));
        let progress =
            crate::loading::LoadingTracker::new(crate::loading::LoadingKind::RemoteMftDirectory);
        let snapshot = super::super::direct::snapshot::load_existing(&client, &root, &progress)
            .await
            .unwrap();
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("child"))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(late);
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn direct_directory_requires_the_current_instance_and_configured_root() {
        use crate::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::ops::ControlFlow;
        struct Fake(
            PathBuf,
            Arc<std::sync::atomic::AtomicBool>,
            bool,
            Arc<std::sync::atomic::AtomicUsize>,
        );
        impl DirectQuery for Fake {
            fn verify(&self) -> io::Result<()> {
                if self.1.load(std::sync::atomic::Ordering::Acquire) {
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
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                if id == 2 {
                    return Ok(QueryPage {
                        entries: Vec::new(),
                        next: None,
                    });
                }
                assert_eq!(id, 1);
                let child = mft::ObservedLink {
                    id: 2,
                    parent_id: 1,
                    link: mft::LinkIdentity {
                        parent: 1,
                        reference: 2,
                        name: "child".into(),
                    },
                    observation: crate::scan::Observation {
                        path: self.0.join("child"),
                        kind: crate::snapshot::EntryKind::Directory,
                        object: None,
                        links: None,
                        bytes: crate::snapshot::ByteSizes {
                            apparent: crate::snapshot::Bytes::Unknown,
                            allocated: crate::snapshot::Bytes::Unknown,
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    },
                }
                .into_provisional_indexed();
                Ok(QueryPage {
                    entries: vec![child],
                    next: None,
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                self.3.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if self.2 {
                    return Ok(None);
                }
                self.2 = true;
                Ok(Some(vec![
                    mft::ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: mft::LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: "child".into(),
                        },
                        observation: crate::scan::Observation {
                            path: self.0.join("child"),
                            kind: crate::snapshot::EntryKind::Directory,
                            object: None,
                            links: None,
                            bytes: crate::snapshot::ByteSizes {
                                apparent: crate::snapshot::Bytes::Unknown,
                                allocated: crate::snapshot::Bytes::Unknown,
                            },
                            observed_at: std::time::SystemTime::UNIX_EPOCH,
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
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let root = std::fs::canonicalize(temp.path()).unwrap().join("root");
        #[cfg(not(windows))]
        let root = temp.path().join("root");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let worker_root = root.clone();
        let valid = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let worker_valid = valid.clone();
        let scan_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_calls = scan_calls.clone();
        let (sender, worker) = mft::spawn_direct_worker(2, move |requests| {
            mft::serve_direct_requests(
                &mut Fake(worker_root, worker_valid, false, worker_calls),
                requests,
            );
            Ok(())
        })
        .unwrap();
        assert!(
            api.attach_direct(dunce::simplified(&root).join(".."), sender.clone())
                .is_err()
        );
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let request = |instance, directory| super::super::direct::mft::DirectDirectoryRequest {
            root: root.clone(),
            instance,
            directory,
            cursor: None,
            limit: 10,
        };
        let response = direct_directory_page(State(api.clone()), Ok(Json(request(None, None))))
            .await
            .unwrap()
            .0;
        assert!(response.provisional);
        assert_eq!(response.instance, instance);
        let client = crate::api::Client::in_process(api.clone());
        let tracker =
            crate::loading::LoadingTracker::new(crate::loading::LoadingKind::RemoteMftDirectory);
        let existing = super::super::direct::snapshot::load_existing(&client, &root, &tracker)
            .await
            .unwrap();
        assert_eq!(existing.root().descendants.directories, 1);
        assert_eq!(scan_calls.load(std::sync::atomic::Ordering::Acquire), 0);
        let roots = client.direct_mft_roots().await.unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].root, root);
        assert_eq!(roots[0].instance, instance);
        assert!(roots[0].provisional);
        assert!(client.has_direct_mft_scope(&root).await.unwrap());
        assert!(
            client
                .has_direct_mft_scope(&root.join("child"))
                .await
                .unwrap()
        );
        assert!(
            !client
                .has_direct_mft_scope(&temp.path().join("other-root"))
                .await
                .unwrap()
        );
        client
            .verify_direct_mft_root(&root, &instance)
            .await
            .unwrap();
        assert!(
            client
                .verify_direct_mft_root(&root, &"a".repeat(32))
                .await
                .is_err()
        );
        valid.store(false, std::sync::atomic::Ordering::Release);
        assert!(matches!(
            client.verify_direct_mft_root(&root, &instance).await,
            Err(crate::api::Error::Response { status: 409, .. })
        ));
        valid.store(true, std::sync::atomic::Ordering::Release);
        let response = client
            .direct_mft_directory(&request(None, None))
            .await
            .unwrap();
        assert!(response.provisional);
        assert_eq!(response.instance, instance);
        let mut pager =
            crate::api::DirectDirectoryPager::new(root.clone(), None, None, 10).unwrap();
        assert!(pager.next_page(&client).await.unwrap().is_some());
        assert_eq!(pager.instance(), Some(instance.as_str()));
        assert!(pager.next_page(&client).await.unwrap().is_none());
        let resolved = client
            .resolve_direct_mft_directory(&root, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.id, crate::snapshot::EntryId(1));
        assert_eq!(resolved.instance, instance);
        let child = client
            .resolve_direct_mft_directory(&root.join("child"), 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.id, crate::snapshot::EntryId(2));
        assert!(
            client
                .resolve_direct_mft_directory(&root.join("missing"), 1)
                .await
                .unwrap()
                .is_none()
        );
        let mut missing = request(None, None);
        missing.root = temp.path().join("other-root");
        assert!(matches!(
            direct_directory_page(State(api.clone()), Ok(Json(missing))).await,
            Err(Failure::MissingRoot)
        ));
        assert!(matches!(
            direct_directory_page(
                State(api.clone()),
                Ok(Json(request(None, Some(crate::snapshot::EntryId(1)))))
            )
            .await,
            Err(Failure::BadRequest)
        ));
        assert!(matches!(
            direct_directory_page(
                State(api.clone()),
                Ok(Json(request(Some("wrong".into()), None)))
            )
            .await,
            Err(Failure::Changed)
        ));
        // Exercise the actual WebSocket handshake and native-path request.
        use futures_util::{SinkExt, StreamExt};
        let listener = crate::api::ListenerConfig {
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
        let (stop, shutdown) = oneshot::channel();
        let server = tokio::spawn(listener.serve(async {
            let _ = shutdown.await;
        }));
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut stale, _) =
            tokio_tungstenite::client_async(format!("ws://{address}/v2/mft/stream"), stream)
                .await
                .unwrap();
        let stale_request = super::super::direct::mft::DirectVerifyRequest {
            root: root.clone(),
            instance: "0".repeat(32),
        };
        stale
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&stale_request).unwrap().into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(3), stale.next()).await.unwrap(),
            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))
        ));
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut socket, _) =
            tokio_tungstenite::client_async(format!("ws://{address}/v2/mft/stream"), stream)
                .await
                .unwrap();
        let open = super::super::direct::mft::DirectVerifyRequest {
            root: root.clone(),
            instance: instance.clone(),
        };
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&open).unwrap().into(),
            ))
            .await
            .unwrap();
        let ready = timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["instance"], instance);
        assert_eq!(ready["resnapshot"], true);
        assert_eq!(ready["continuity"], "unknown");
        let batch = timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let batch: serde_json::Value = serde_json::from_str(&batch).unwrap();
        assert_eq!(batch["event"]["type"], "batch");
        assert_eq!(batch["event"]["sequence"], 1);
        assert_eq!(batch["event"]["entries"].as_array().unwrap().len(), 1);
        let old_bridge_progress = Progress {
            root: root.clone(),
            phase: RefreshPhase::Queued,
            observed: 0,
            issues: 0,
            message: Some("old bridge snapshot".into()),
            loading: None,
        };
        api.bridged_progress(old_bridge_progress.clone());
        api.clear_bridged_progress(&[root.clone(), root.clone()]);
        #[cfg(windows)]
        {
            let alias = dunce::simplified(&root).to_path_buf();
            assert_ne!(alias, root);
            let mut aliased_progress = old_bridge_progress.clone();
            aliased_progress.root = alias.clone();
            api.bridged_progress(aliased_progress);
            api.clear_bridged_progress(&[alias]);
        }
        let status = client.status().await.unwrap();
        let progress = status
            .progress
            .iter()
            .find(|item| item.root == root)
            .unwrap();
        assert_eq!(progress.phase, RefreshPhase::Scanning);
        assert_eq!(progress.observed, 1);
        assert_eq!(
            progress.loading,
            Some(crate::loading::LoadingProgress {
                kind: crate::loading::LoadingKind::Mft,
                completed: 1,
                total: None,
            })
        );
        let finished = timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let finished: serde_json::Value = serde_json::from_str(&finished).unwrap();
        assert_eq!(finished["event"]["type"], "finished");
        let status = client.status().await.unwrap();
        let progress = status
            .progress
            .iter()
            .find(|item| item.root == root)
            .unwrap();
        assert_eq!(progress.phase, RefreshPhase::Complete);
        assert_eq!(progress.observed, 1);
        assert!(progress.message.as_deref().unwrap().contains("provisional"));
        api.direct_ready_progress(&root, &instance);
        api.direct_ready_progress(&root, "old-instance");
        let stale_observer =
            direct_live_observer(api.clone(), root.clone(), instance.clone(), Arc::new(()));
        stale_observer(&super::super::direct::live::DirectLiveEvent::Invalidated { sequence: 1 });
        let status = client.status().await.unwrap();
        assert_eq!(
            status
                .progress
                .iter()
                .find(|item| item.root == root)
                .unwrap()
                .phase,
            RefreshPhase::Complete
        );
        let mut direct = client.subscribe_direct_mft(&root, &instance).await.unwrap();
        assert_eq!(direct.continuity(), mft::DirectContinuity::Unknown);
        assert!(matches!(
            direct.recv().await.unwrap(),
            super::super::direct::live::DirectLiveEvent::Finished { .. }
        ));
        valid.store(false, std::sync::atomic::Ordering::Release);
        assert!(matches!(
            timeout(Duration::from_secs(3), direct.recv())
                .await
                .unwrap(),
            Err(super::super::Error::DirectResnapshot)
        ));
        let invalidated = timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let invalidated: serde_json::Value = serde_json::from_str(&invalidated).unwrap();
        assert_eq!(invalidated["event"]["type"], "invalidated");
        assert_eq!(
            api.start_background_direct(&root, &instance)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let status = client.status().await.unwrap();
        let progress = status
            .progress
            .iter()
            .find(|item| item.root == root)
            .unwrap();
        assert_eq!(progress.phase, RefreshPhase::Queued);
        api.bridged_progress(old_bridge_progress);
        let status = client.status().await.unwrap();
        assert_eq!(
            status
                .progress
                .iter()
                .find(|item| item.root == root)
                .unwrap()
                .message
                .as_deref(),
            Some("old bridge snapshot")
        );
        api.clear_bridged_progress(std::slice::from_ref(&root));
        assert!(
            !client
                .status()
                .await
                .unwrap()
                .progress
                .iter()
                .any(|item| item.root == root)
        );
        valid.store(true, std::sync::atomic::Ordering::Release);
        let progress =
            crate::loading::LoadingTracker::new(crate::loading::LoadingKind::RemoteMftDirectory);
        let snapshot = super::super::direct::snapshot::load(&client, &root, &progress)
            .await
            .unwrap();
        assert_eq!(snapshot.root().coverage, crate::snapshot::Coverage::Partial);
        assert_eq!(snapshot.root().descendants.directories, 1);
        drop(direct);
        drop(socket);
        api.stop();
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        worker.join().unwrap().unwrap();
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
        let frame = api.inner.preview.borrow().get(&root).cloned().unwrap();
        assert!(matches!(
            serde_json::from_str::<StreamEvent>(&frame.json).unwrap(),
            StreamEvent::Preview {
                generation: 2,
                snapshot: Some(_),
                ..
            }
        ));
        api.preview(crate::daemon::Preview::Clear { generation: 2 });
        let frame = api.inner.preview.borrow().get(&root).cloned().unwrap();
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

    #[test]
    fn completed_preview_cannot_be_replaced_by_an_old_frame() {
        use crate::snapshot::LocalSnapshotProvider;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let publish = |generation| {
            api.preview(crate::daemon::Preview::Snapshot {
                generation,
                base: Revision(0),
                root: root.clone(),
                snapshot: snapshot.clone(),
            })
        };
        publish(2);
        publish(1);
        assert_eq!(api.inner.preview.borrow().get(&root).unwrap().generation, 2);
        api.progress(Progress {
            root: root.clone(),
            phase: super::super::RefreshPhase::Complete,
            observed: 1,
            issues: 0,
            message: None,
            loading: None,
        });
        publish(2);
        api.preview(crate::daemon::Preview::Clear { generation: 2 });
        let frame = api.inner.preview.borrow().get(&root).cloned().unwrap();
        assert!(frame.terminal);
        assert!(matches!(
            serde_json::from_str::<StreamEvent>(&frame.json).unwrap(),
            StreamEvent::Preview {
                generation: 2,
                snapshot: None,
                ..
            }
        ));
        publish(3);
        let frame = api.inner.preview.borrow().get(&root).cloned().unwrap();
        assert!(!frame.terminal);
        assert!(matches!(
            serde_json::from_str::<StreamEvent>(&frame.json).unwrap(),
            StreamEvent::Preview {
                generation: 3,
                snapshot: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn rejected_late_paged_preview_does_not_keep_a_live_handle() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let mut first = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        api.preview(crate::daemon::Preview::Paged(
            first.publish(7, Revision(0)).unwrap(),
        ));
        api.progress(Progress {
            root: root.clone(),
            phase: super::super::RefreshPhase::Complete,
            observed: 0,
            issues: 0,
            message: None,
            loading: None,
        });
        let mut later = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let late = later.publish(7, Revision(0)).unwrap();
        let (epoch, revision) = (late.epoch, late.revision);
        api.preview(crate::daemon::Preview::Paged(late));
        assert!(api.inner.preview.borrow().get(&root).unwrap().terminal);
        assert!(
            api.inner
                .preview_pages
                .get(&root, 7, epoch, revision)
                .is_err()
        );
    }

    #[test]
    fn remote_paged_preview_rejects_regressing_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let publish = |base, epoch, revision, sized, found, complete| {
            api.preview(crate::daemon::Preview::RemotePaged {
                generation: 9,
                base: Revision(base),
                root: root.clone(),
                paged: super::super::PreviewDescriptor {
                    epoch,
                    revision: Revision(revision),
                    files_sized: sized,
                    files_found: found,
                    discovery_complete: complete,
                },
            });
        };
        publish(2, 4, 5, 3, 6, false);
        publish(2, 4, 4, 3, 6, false);
        publish(2, 4, 6, 2, 6, false);
        publish(3, 4, 6, 4, 6, false);
        publish(2, 3, 9, 4, 6, false);
        let current = api.inner.preview.borrow().get(&root).cloned().unwrap();
        let descriptor = current.descriptor.as_ref().unwrap();
        assert_eq!(
            (
                current.base,
                descriptor.epoch,
                descriptor.revision,
                descriptor.files_sized
            ),
            (Revision(2), 4, Revision(5), 3)
        );
        publish(2, 4, 6, 4, 6, true);
        publish(2, 4, 7, 5, 7, true);
        assert_eq!(
            api.inner
                .preview
                .borrow()
                .get(&root)
                .unwrap()
                .descriptor
                .as_ref()
                .unwrap()
                .files_found,
            6
        );
        publish(3, 5, 1, 0, 0, false);
        let current = api.inner.preview.borrow().get(&root).cloned().unwrap();
        assert_eq!(
            (current.base, current.descriptor.as_ref().unwrap().epoch),
            (Revision(3), 5)
        );
    }

    #[test]
    fn completion_is_not_published_before_the_preview_is_cleared() {
        use crate::snapshot::LocalSnapshotProvider;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        api.preview(crate::daemon::Preview::Snapshot {
            generation: 1,
            base: Revision(0),
            root: root.clone(),
            snapshot,
        });
        let preview = api.inner.preview.borrow();
        let progress = api.inner.progress.subscribe();
        let (started, ready) = std::sync::mpsc::channel();
        let worker_api = api.clone();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            worker_api.progress(Progress {
                root,
                phase: super::super::RefreshPhase::Complete,
                observed: 1,
                issues: 0,
                message: None,
                loading: None,
            });
        });
        ready.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !progress.has_changed().unwrap(),
            "completion preceded preview clearing"
        );
        drop(preview);
        worker.join().unwrap();
        assert!(progress.has_changed().unwrap());
    }

    #[tokio::test]
    async fn clearing_one_root_survives_another_roots_preview() {
        use crate::snapshot::LocalSnapshotProvider;
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let first_snapshot = crate::scan::NativeSnapshotProvider.open(&first).unwrap();
        let second_snapshot = crate::scan::NativeSnapshotProvider.open(&second).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let mut stream = client.subscribe_preview(Revision(0)).await.unwrap();
        for (root, generation, snapshot) in
            [(&first, 1, first_snapshot), (&second, 2, second_snapshot)]
        {
            api.preview(crate::daemon::Preview::Snapshot {
                generation,
                base: Revision(0),
                root: root.clone(),
                snapshot,
            });
            timeout(Duration::from_secs(3), async {
                loop {
                    if matches!(stream.recv().await.unwrap(), StreamEvent::Preview { generation: observed, snapshot: Some(_), .. } if observed == generation) { break; }
                }
            }).await.unwrap();
        }
        let mut late = client.subscribe_preview(Revision(0)).await.unwrap();
        let mut generations = BTreeSet::new();
        timeout(Duration::from_secs(3), async {
            while generations.len() < 2 {
                if let StreamEvent::Preview {
                    generation,
                    snapshot: Some(_),
                    ..
                } = late.recv().await.unwrap()
                {
                    generations.insert(generation);
                }
            }
        })
        .await
        .expect("late client did not receive both active roots");
        assert_eq!(generations, BTreeSet::from([1, 2]));
        api.preview(crate::daemon::Preview::Clear { generation: 1 });
        timeout(Duration::from_secs(3), async {
            loop {
                if matches!(stream.recv().await.unwrap(), StreamEvent::Preview { generation: 1, root, snapshot: None, paged: None, problem: None, .. } if root == first) { break; }
            }
        }).await.expect("the first root's preview was not cleared");
        api.stop();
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

    #[tokio::test]
    async fn forced_refresh_waits_for_disconnected_indexer_scope_without_authorizing_it() {
        struct Disconnected;
        impl Refresh for Disconnected {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn roots_if_available(&self) -> Option<Vec<PathBuf>> {
                None
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[scan]).unwrap();
        let api = Api::new(index.clone(), Arc::new(Disconnected)).unwrap();
        assert!(matches!(
            force_refresh(
                State(api.clone()),
                Ok(Json(RootRequest { root: root.clone() }))
            )
            .await,
            Err(Failure::ForceBusy)
        ));
        assert!(matches!(
            force_refresh(
                State(api.clone()),
                Ok(Json(RootRequest {
                    root: temp.path().join("other")
                }))
            )
            .await,
            Err(Failure::RefreshScope)
        ));
        assert!(api.inner.forced.lock().unwrap().is_empty());
        let unconfigured = Api::new(index, Arc::new(NoRoots)).unwrap();
        assert!(matches!(
            force_refresh(State(unconfigured), Ok(Json(RootRequest { root }))).await,
            Err(Failure::RefreshScope)
        ));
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
