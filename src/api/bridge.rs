//! Bounded messages for a local indexer/server connection.
//!
//! This codec is not an authentication mechanism. The transport must restrict
//! access to the owner of the index and authenticate its peer before using it.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{RefreshReply, RootRequest, StreamEvent};

/// Admission boundary implemented by the indexer. Completion is sent only
/// after the requested scan has finished its commit or failed.
pub trait IndexerControl: Send + Sync + 'static {
    #[cfg(test)]
    fn observe_restart_frame(&self) {}
    fn roots(&self) -> Vec<std::path::PathBuf>;
    fn refresh(&self, root: &std::path::Path) -> RefreshReply;
    fn force(&self, root: &std::path::Path, completion: super::ReconcileCompletion) -> Option<u64>;
    fn reconcile(
        &self,
        _root: &std::path::Path,
        _path: Option<&std::path::Path>,
        _completion: super::ReconcileCompletion,
    ) -> bool {
        false
    }
    /// Return the current direct source for a configured root. The generation
    /// must change whenever its worker or underlying volume changes.
    fn direct_source(&self, _root: &std::path::Path) -> Option<DirectSource> {
        None
    }
    fn direct_roots(&self) -> Vec<DirectAnnouncement> {
        Vec::new()
    }
    /// Subscribe to an indexer-owned direct traversal, if one is active.
    /// A receiver must discard its view on a gap or invalidation.
    fn direct_feed(
        &self,
        _root: &std::path::Path,
        _instance: &str,
    ) -> io::Result<Option<DirectFeed>> {
        Ok(None)
    }
    /// Whether scan requests must subscribe to an indexer-owned publisher.
    fn shared_direct_feed(&self) -> bool {
        false
    }
    /// Reserve the replacement while a bridge restart is in flight.
    fn reserve_direct_restart(
        &self,
        _root: &std::path::Path,
        _instance: &str,
    ) -> io::Result<Option<super::BridgeDirectReservation>> {
        Ok(None)
    }
    fn restart_direct(
        &self,
        _root: &std::path::Path,
        _instance: &str,
    ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "direct restart unavailable",
        ))
    }
}

/// A bounded subscription to a single direct-MFT generation. The terminal
/// watch also serves late subscribers after the initial traversal finished.
pub struct DirectFeed {
    events: tokio::sync::broadcast::Receiver<std::sync::Arc<super::direct::live::DirectLiveEvent>>,
    terminal:
        tokio::sync::watch::Receiver<Option<std::sync::Arc<super::direct::live::DirectLiveEvent>>>,
    finished: bool,
    pending: Option<std::sync::Arc<super::direct::live::DirectLiveEvent>>,
}

impl DirectFeed {
    fn check_valid(&self) -> io::Result<()> {
        if matches!(
            self.terminal.borrow().as_deref(),
            Some(super::direct::live::DirectLiveEvent::Invalidated { .. })
        ) {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct MFT feed invalidated",
            ))
        } else {
            Ok(())
        }
    }
    pub(crate) fn new(
        events: tokio::sync::broadcast::Receiver<
            std::sync::Arc<super::direct::live::DirectLiveEvent>,
        >,
        terminal: tokio::sync::watch::Receiver<
            Option<std::sync::Arc<super::direct::live::DirectLiveEvent>>,
        >,
    ) -> Self {
        Self {
            events,
            terminal,
            finished: false,
            pending: None,
        }
    }

    pub async fn next(
        &mut self,
    ) -> io::Result<std::sync::Arc<super::direct::live::DirectLiveEvent>> {
        use super::direct::live::DirectLiveEvent;
        use tokio::sync::broadcast::error::TryRecvError;
        loop {
            if matches!(
                self.terminal.borrow().as_deref(),
                Some(DirectLiveEvent::Invalidated { .. })
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct MFT feed invalidated",
                ));
            }
            match self
                .pending
                .take()
                .map_or_else(|| self.events.try_recv(), Ok)
            {
                Ok(event) => {
                    if matches!(event.as_ref(), DirectLiveEvent::Invalidated { .. }) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "direct MFT feed invalidated",
                        ));
                    }
                    if !self.finished
                        && let DirectLiveEvent::Batch { sequence, .. } = event.as_ref()
                    {
                        let terminal = self.terminal.borrow().clone();
                        if let Some(finished) = terminal
                            && matches!(finished.as_ref(), DirectLiveEvent::Finished { sequence: last } if sequence > last)
                        {
                            self.pending = Some(event);
                            self.finished = true;
                            return Ok(finished);
                        }
                    }
                    if matches!(event.as_ref(), DirectLiveEvent::Finished { .. }) {
                        if self.finished {
                            continue;
                        }
                        self.finished = true;
                    }
                    return Ok(event);
                }
                Err(TryRecvError::Lagged(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct MFT feed fell behind",
                    ));
                }
                Err(TryRecvError::Closed) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "direct MFT feed closed",
                    ));
                }
                Err(TryRecvError::Empty) => {}
            }
            let terminal = self.terminal.borrow_and_update().clone();
            match terminal.as_deref() {
                Some(DirectLiveEvent::Invalidated { .. }) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct MFT feed invalidated",
                    ));
                }
                Some(DirectLiveEvent::Finished { .. }) if !self.finished => {
                    // The publisher stores Finished after sending all batches.
                    // Drain anything that arrived between the first empty
                    // check and observing the terminal watch.
                    match self.events.try_recv() {
                        Ok(event) => {
                            self.pending = Some(event);
                            continue;
                        }
                        Err(TryRecvError::Lagged(_)) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "direct MFT feed fell behind",
                            ));
                        }
                        Err(TryRecvError::Closed) | Err(TryRecvError::Empty) => {}
                    }
                    self.finished = true;
                    return Ok(terminal.expect("checked terminal"));
                }
                _ => {}
            }
            tokio::select! {
                event = self.events.recv() => match event {
                    Ok(event) => {
                        self.pending = Some(event);
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return Err(io::Error::new(io::ErrorKind::InvalidData, "direct MFT feed fell behind")),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Err(io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT feed closed")),
                },
                changed = self.terminal.changed() => if changed.is_err() { return Err(io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT feed closed")); },
            }
        }
    }
}

/// Split a publisher batch into bounded bridge replies without allowing a
/// second consumer to advance the underlying MFT cursor.
struct SharedDirectCursor {
    feed: DirectFeed,
    entries: std::collections::VecDeque<crate::index::IndexedEntry>,
    directories: std::collections::VecDeque<super::direct::mft::DirectoryProgress>,
    finished: bool,
}

impl SharedDirectCursor {
    fn new(feed: DirectFeed) -> Self {
        Self {
            feed,
            entries: Default::default(),
            directories: Default::default(),
            finished: false,
        }
    }

    async fn scan(&mut self, limit: usize) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        use super::direct::live::DirectLiveEvent;
        self.feed.check_valid()?;
        if !(1..=1024).contains(&limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct feed batch limit",
            ));
        }
        if self.entries.is_empty() && !self.directories.is_empty() {
            return Ok(Some(Vec::new()));
        }
        if self.entries.is_empty() && self.directories.is_empty() {
            let event = if self.finished {
                match tokio::time::timeout(std::time::Duration::from_millis(100), self.feed.next())
                    .await
                {
                    Ok(result) => Some(result?),
                    Err(_) => None,
                }
            } else {
                Some(self.feed.next().await?)
            };
            if let Some(event) = event {
                match event.as_ref() {
                    DirectLiveEvent::Batch {
                        entries,
                        directories,
                        ..
                    } => {
                        if entries.len() > super::direct::live::MAX_BATCH_ITEMS
                            || directories.len() > super::direct::live::MAX_DIRECTORY_UPDATES
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "direct feed batch exceeds its bound",
                            ));
                        }
                        self.entries.extend(entries.iter().cloned());
                        self.directories.extend(directories.iter().cloned());
                    }
                    DirectLiveEvent::Finished { .. } => self.finished = true,
                    DirectLiveEvent::Invalidated { .. } => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "direct feed invalidated",
                        ));
                    }
                }
            }
        }
        if self.entries.is_empty() && self.directories.is_empty() && self.finished {
            return Ok(None);
        }
        Ok(Some(
            self.entries
                .drain(..limit.min(self.entries.len()))
                .collect(),
        ))
    }

    fn updates(&mut self, limit: usize) -> io::Result<Vec<super::direct::mft::DirectoryProgress>> {
        self.feed.check_valid()?;
        if !(1..=1024).contains(&limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct update limit",
            ));
        }
        if !self.entries.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .directories
            .drain(..limit.min(self.directories.len()))
            .collect())
    }
}

#[derive(Clone)]
pub struct DirectSource {
    pub instance: String,
    pub sender: super::direct::mft::DirectRequestSender,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectAnnouncement {
    #[serde(with = "crate::api::codec::path")]
    pub root: std::path::PathBuf,
    pub instance: String,
    pub startup: super::direct::mft::DirectStartupStatus,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum DirectOperation {
    Verify,
    Page {
        directory: u64,
        cursor: Option<String>,
        max_work: usize,
        limit: usize,
    },
    Scan {
        max_work: usize,
        limit: usize,
    },
    Follow {
        limit: usize,
    },
    Updates {
        limit: usize,
    },
    Lookup {
        id: u64,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DirectResult {
    Verified,
    Page {
        page: super::direct::mft::QueryPage,
    },
    Scan {
        entries: Option<Vec<crate::index::IndexedEntry>>,
    },
    Updates {
        directories: Vec<super::direct::mft::DirectoryProgress>,
    },
    Lookup {
        observation: WireObservation,
    },
}

#[derive(Serialize, Deserialize)]
pub struct WireObservation {
    #[serde(with = "crate::api::codec::path")]
    pub path: std::path::PathBuf,
    pub kind: crate::snapshot::EntryKind,
    pub object: Option<crate::snapshot::ObjectId>,
    pub links: Option<u64>,
    pub bytes: crate::snapshot::ByteSizes,
    #[serde(with = "crate::api::codec::time")]
    pub observed_at: std::time::SystemTime,
    #[serde(with = "crate::api::codec::optional_time")]
    pub modified_at: Option<std::time::SystemTime>,
    #[serde(with = "crate::api::codec::optional_time")]
    pub created_at: Option<std::time::SystemTime>,
}

impl From<crate::scan::Observation> for WireObservation {
    fn from(value: crate::scan::Observation) -> Self {
        Self {
            path: value.path,
            kind: value.kind,
            object: value.object,
            links: value.links,
            bytes: value.bytes,
            observed_at: value.observed_at,
            modified_at: value.modified_at,
            created_at: value.created_at,
        }
    }
}

impl From<WireObservation> for crate::scan::Observation {
    fn from(value: WireObservation) -> Self {
        Self {
            path: value.path,
            kind: value.kind,
            object: value.object,
            links: value.links,
            bytes: value.bytes,
            observed_at: value.observed_at,
            modified_at: value.modified_at,
            created_at: value.created_at,
        }
    }
}

impl std::fmt::Debug for DirectResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Verified => "Verified",
            Self::Page { .. } => "Page",
            Self::Scan { .. } => "Scan",
            Self::Updates { .. } => "Updates",
            Self::Lookup { .. } => "Lookup",
        })
    }
}

impl IndexerControl for crate::daemon::RefreshHandle {
    fn roots(&self) -> Vec<std::path::PathBuf> {
        self.roots()
    }

    fn refresh(&self, root: &std::path::Path) -> RefreshReply {
        use crate::daemon::RefreshRequest;
        match self.request_refresh(root) {
            RefreshRequest::Queued => RefreshReply::Queued,
            RefreshRequest::AlreadyPending => RefreshReply::AlreadyPending,
            RefreshRequest::Fresh => RefreshReply::Fresh,
            RefreshRequest::UnknownRoot | RefreshRequest::Stopping => RefreshReply::Busy,
        }
    }

    fn force(&self, root: &std::path::Path, completion: super::ReconcileCompletion) -> Option<u64> {
        self.force_refresh(root, completion)
    }

    fn reconcile(
        &self,
        root: &std::path::Path,
        path: Option<&std::path::Path>,
        completion: super::ReconcileCompletion,
    ) -> bool {
        match path {
            Some(path) => self.reconcile_path_after_mutation(root, path, completion),
            None => self.reconcile_after_mutation(root, completion),
        }
    }
}

pub mod endpoint;
pub mod proxy;
mod scan_lease;
pub use scan_lease::ScanToken;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

/// The latest complete provisional state for one root.
#[derive(Clone)]
pub struct SequencedPreview {
    pub sequence: u64,
    generation: u64,
    base: crate::index::Revision,
    terminal: bool,
    retained_bytes: usize,
    pub preview: crate::daemon::Preview,
    registry: crate::index::preview::PreviewRegistry,
}

pub type PreviewUpdates = BTreeMap<std::path::PathBuf, std::sync::Arc<SequencedPreview>>;

type PreviewState = (
    u64,
    tokio::sync::watch::Sender<PreviewUpdates>,
    crate::index::preview::PreviewRegistry,
    BTreeMap<u64, (std::path::PathBuf, u64)>,
);

#[derive(Clone)]
pub struct PreviewPublisher(std::sync::Arc<std::sync::Mutex<PreviewState>>);

impl PreviewPublisher {
    pub fn channel() -> (Self, tokio::sync::watch::Receiver<PreviewUpdates>) {
        let (sender, receiver) = tokio::sync::watch::channel(BTreeMap::new());
        (
            Self(std::sync::Arc::new(std::sync::Mutex::new((
                0,
                sender,
                crate::index::preview::PreviewRegistry::default(),
                BTreeMap::new(),
            )))),
            receiver,
        )
    }

    pub fn publish(&self, preview: crate::daemon::Preview) {
        self.publish_with_limit(preview, 63 * 1024 * 1024);
    }

    /// Close the current root generation before publishing terminal progress.
    /// This also fences late callbacks after an indexer/server reconnect.
    pub fn finish_root(&self, root: &std::path::Path) {
        let mut state = self.0.lock().expect("preview publisher lock");
        let current = state.1.borrow();
        let matching = if let Some(prior) = current.get(root) {
            Some((root.to_owned(), prior.clone()))
        } else {
            let mut matches = current
                .iter()
                .filter(|(path, _)| dunce::simplified(path) == dunce::simplified(root));
            let first = matches
                .next()
                .map(|(path, prior)| (path.clone(), prior.clone()));
            if matches.next().is_some() {
                None
            } else {
                first
            }
        };
        drop(current);
        let Some((root, prior)) = matching else {
            return;
        };
        if prior.terminal {
            return;
        }
        if let Some((path, epoch)) = state.3.remove(&prior.generation) {
            let _ = state.2.close(&path, prior.generation, epoch);
        }
        let Some(next) = state.0.checked_add(1) else {
            eprintln!("zdirstat bridge preview sequence exhausted");
            return;
        };
        state.0 = next;
        let update = std::sync::Arc::new(SequencedPreview {
            sequence: next,
            generation: prior.generation,
            base: prior.base,
            terminal: true,
            retained_bytes: 4096,
            preview: crate::daemon::Preview::Clear {
                generation: prior.generation,
            },
            registry: state.2.clone(),
        });
        state.1.send_modify(|current| {
            current.insert(root, update);
        });
    }

    fn publish_with_limit(&self, mut preview: crate::daemon::Preview, limit: usize) {
        let mut state = self.0.lock().expect("preview publisher lock");
        let (root, generation, base, cost) = match &preview {
            crate::daemon::Preview::Snapshot {
                generation,
                base,
                root,
                snapshot,
            } => {
                let entries = snapshot.entries().fold(0usize, |bytes, entry| {
                    bytes
                        .saturating_add(2048)
                        .saturating_add(entry.path.as_os_str().len().saturating_mul(4))
                });
                let issues = snapshot.issues().iter().fold(0usize, |bytes, issue| {
                    bytes
                        .saturating_add(1024)
                        .saturating_add(issue.path.as_os_str().len().saturating_mul(4))
                        .saturating_add(issue.message.len())
                });
                (
                    root.clone(),
                    *generation,
                    *base,
                    entries.saturating_add(issues),
                )
            }
            crate::daemon::Preview::Paged(handle) => {
                (handle.root.clone(), handle.generation, handle.base, 4096)
            }
            crate::daemon::Preview::Failed {
                generation,
                base,
                root,
                message,
            } => (
                root.clone(),
                *generation,
                *base,
                4096usize.saturating_add(message.len()),
            ),
            crate::daemon::Preview::Clear { generation } => {
                let current = state.1.borrow();
                let Some((root, prior)) = current
                    .iter()
                    .find(|(_, prior)| prior.generation == *generation)
                else {
                    return;
                };
                let base = match &prior.preview {
                    crate::daemon::Preview::Snapshot { base, .. }
                    | crate::daemon::Preview::Failed { base, .. } => *base,
                    crate::daemon::Preview::Paged(handle) => handle.base,
                    _ => return,
                };
                (root.clone(), *generation, base, 4096)
            }
            crate::daemon::Preview::RemotePaged { .. } => return,
        };
        let (count, bytes, exists) = {
            let current = state.1.borrow();
            let prior = if let Some(exact) = current.get(&root) {
                Some(exact)
            } else {
                let mut matches = current
                    .iter()
                    .filter(|(path, _)| dunce::simplified(path) == dunce::simplified(&root));
                let first = matches.next().map(|(_, prior)| prior);
                if matches.next().is_some() {
                    eprintln!("zdirstat rejected an indexer preview with an ambiguous root alias");
                    return;
                }
                first
            };
            if prior.is_some_and(|prior| {
                generation < prior.generation || (generation == prior.generation && prior.terminal)
            }) {
                return;
            }
            (
                current.len(),
                current
                    .iter()
                    .filter(|(path, _)| **path != root)
                    .fold(0usize, |bytes, (_, item)| {
                        bytes.saturating_add(item.retained_bytes)
                    }),
                current.contains_key(&root),
            )
        };
        if !exists && count >= MAX_PENDING {
            eprintln!("zdirstat bridge preview root limit reached");
            return;
        }
        // Reserve room for failure and clear markers so overflow cannot hide
        // the invalidation of an already-published root.
        let cost = if !matches!(preview, crate::daemon::Preview::Clear { .. })
            && bytes.saturating_add(cost) > limit
        {
            preview = crate::daemon::Preview::Failed {
                generation,
                base,
                root: root.clone(),
                message: "Live previews exceed the indexer memory limit".into(),
            };
            4096
        } else {
            cost
        };
        let keep_paged = matches!(preview, crate::daemon::Preview::Paged(_));
        let obsolete: Vec<_> = state
            .3
            .iter()
            .filter(|(old, (path, _))| path == &root && (!keep_paged || **old != generation))
            .map(|(old, (path, epoch))| (*old, path.clone(), *epoch))
            .collect();
        for (old, path, epoch) in obsolete {
            state.3.remove(&old);
            let _ = state.2.close(&path, old, epoch);
        }
        match &preview {
            crate::daemon::Preview::Paged(handle) => {
                if let Err(error) = state.2.publish(handle.clone()) {
                    eprintln!("zdirstat could not publish indexer preview: {error}");
                    return;
                }
                state.3.retain(|generation, (root, _)| {
                    *generation == handle.generation || root != &handle.root
                });
                state
                    .3
                    .insert(handle.generation, (handle.root.clone(), handle.epoch));
            }
            crate::daemon::Preview::Clear { generation }
            | crate::daemon::Preview::Failed { generation, .. } => {
                if let Some((root, epoch)) = state.3.remove(generation) {
                    let _ = state.2.close(&root, *generation, epoch);
                }
            }
            crate::daemon::Preview::Snapshot { .. }
            | crate::daemon::Preview::RemotePaged { .. } => {}
        }
        let Some(next) = state.0.checked_add(1) else {
            eprintln!("zdirstat bridge preview sequence exhausted");
            return;
        };
        state.0 = next;
        let update = std::sync::Arc::new(SequencedPreview {
            sequence: state.0,
            generation,
            base,
            terminal: false,
            retained_bytes: cost,
            preview,
            registry: state.2.clone(),
        });
        state.1.send_modify(|current| {
            current.insert(root, update);
        });
    }
}

/// The same upper bound used for a public WebSocket message.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
// Version 2 adds a distinct follow operation; peers must agree before either
// side can safely distinguish an idle follow poll from initial discovery.
pub const PROTOCOL_VERSION: u8 = 2;
const MAX_PENDING: usize = 64;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const DIRECT_BUSY_RESPONSE: &str = "direct source busy";

/// Tracks outstanding forced scans for one authenticated indexer connection.
/// Replacing or losing the connection invalidates every pending request.
#[derive(Default)]
pub struct SessionFence {
    instance: Option<String>,
    pending: BTreeMap<u64, Option<u64>>,
}

impl SessionFence {
    /// Returns request IDs that must be failed by the caller.
    pub fn attach(&mut self, instance: String) -> io::Result<Vec<u64>> {
        if instance.len() != 32 || !instance.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid bridge instance",
            ));
        }
        let interrupted = self.disconnect();
        self.instance = Some(instance);
        Ok(interrupted)
    }

    pub fn disconnect(&mut self) -> Vec<u64> {
        self.instance = None;
        std::mem::take(&mut self.pending).into_keys().collect()
    }

    pub fn begin(&mut self, id: u64) -> io::Result<()> {
        if self.instance.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "indexer bridge is disconnected",
            ));
        }
        if self.pending.len() >= MAX_PENDING {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many bridge requests",
            ));
        }
        if self.pending.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate bridge request ID",
            ));
        }
        self.pending.insert(id, None);
        Ok(())
    }

    pub fn admit(&mut self, id: u64, generation: u64) -> io::Result<()> {
        if self
            .pending
            .values()
            .any(|value| *value == Some(generation))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate bridge generation",
            ));
        }
        let pending = self
            .pending
            .get_mut(&id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown bridge request"))?;
        if pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bridge request already admitted",
            ));
        }
        *pending = Some(generation);
        Ok(())
    }

    pub fn accepts(&self, instance: &str, generation: u64) -> bool {
        self.instance.as_deref() == Some(instance)
            && self
                .pending
                .values()
                .any(|value| *value == Some(generation))
    }

    /// Remove a request rejected before a generation was assigned.
    pub fn reject(&mut self, id: u64) -> bool {
        if self.pending.get(&id) != Some(&None) {
            return false;
        }
        self.pending.remove(&id);
        true
    }

    pub fn finish(&mut self, id: u64, instance: &str, generation: u64) -> bool {
        if self.instance.as_deref() != Some(instance)
            || self.pending.get(&id) != Some(&Some(generation))
        {
            return false;
        }
        self.pending.remove(&id);
        true
    }
}

/// Requests and their replies carry an ID so concurrent work cannot be
/// confused with a later request after a connection is replaced.
#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub version: u8,
    pub id: u64,
    pub message: T,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Roots,
    DirectRoots,
    ClaimScan {
        root: RootRequest,
        instance: String,
    },
    RecoverScan {
        root: RootRequest,
        instance: String,
    },
    RestartDirect {
        root: RootRequest,
        instance: String,
        lease: Option<ScanToken>,
    },
    Refresh {
        root: RootRequest,
    },
    Force {
        root: RootRequest,
    },
    Reconcile {
        root: RootRequest,
        #[serde(default, with = "crate::api::codec::optional_path")]
        path: Option<std::path::PathBuf>,
    },
    PreviewPage {
        request: super::PreviewDirectoryRequest,
    },
    Direct {
        root: RootRequest,
        instance: String,
        operation: DirectOperation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<ScanToken>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "bounded responses avoid a separate per-page allocation"
)]
pub enum Response {
    /// A fresh unpredictable value on each indexer start fences old tickets.
    Hello {
        instance: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        roots: Option<Vec<RootRequest>>,
        #[serde(default)]
        reconcile: bool,
    },
    Roots {
        roots: Vec<RootRequest>,
    },
    DirectRoots {
        roots: Vec<DirectAnnouncement>,
    },
    ScanClaim {
        token: Option<ScanToken>,
        error: Option<String>,
    },
    DirectRestart {
        instance: Option<String>,
        error: Option<String>,
    },
    Refresh {
        reply: RefreshReply,
    },
    /// A generation is assigned only after the indexer accepts the request.
    Force {
        generation: Option<u64>,
    },
    Reconcile {
        accepted: bool,
    },
    Reconciled {
        error: Option<String>,
    },
    Completed {
        generation: u64,
        error: Option<String>,
    },
    /// Preview events remain provisional; they do not advance the index.
    Event {
        event: Box<StreamEvent>,
    },
    PreviewPage {
        page: Option<super::PreviewDirectoryPage>,
        error: Option<String>,
    },
    Direct {
        result: Option<DirectResult>,
        error: Option<String>,
    },
}

struct Limited(Vec<u8>);

impl Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FRAME_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "local bridge frame too large",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write one complete length-prefixed frame, rejecting oversize data before
/// writing any part of it to the connection.
fn encode<T: Serialize>(id: u64, message: T) -> io::Result<Vec<u8>> {
    let mut body = Limited(Vec::new());
    serde_json::to_writer(
        &mut body,
        &Envelope {
            version: PROTOCOL_VERSION,
            id,
            message,
        },
    )
    .map_err(io::Error::other)?;
    Ok(body.0)
}

pub fn write_frame<T: Serialize>(writer: &mut impl Write, id: u64, message: T) -> io::Result<()> {
    let body = encode(id, message)?;
    writer.write_all(&(body.len() as u32).to_be_bytes())?;
    writer.write_all(&body)
}

/// Read exactly one bounded frame. A malformed length, body or protocol
/// version closes the connection instead of attempting to recover framing.
pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Envelope<T>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let len = frame_length(header)?;
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    decode(&bytes)
}

fn frame_length(header: [u8; 4]) -> io::Result<usize> {
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid local bridge frame length",
        ));
    }
    Ok(len)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<Envelope<T>> {
    let frame: Envelope<T> = serde_json::from_slice(bytes).map_err(io::Error::other)?;
    if frame.version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported local bridge protocol version",
        ));
    }
    Ok(frame)
}

/// Asynchronous equivalent for Unix sockets and Windows named pipes. Callers
/// must put a deadline around this operation and close a cancelled connection.
pub async fn write_frame_async<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    id: u64,
    message: T,
) -> io::Result<()> {
    let body = encode(id, message)?;
    writer.write_all(&(body.len() as u32).to_be_bytes()).await?;
    writer.write_all(&body).await
}

pub async fn read_frame_async<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<Envelope<T>> {
    read_limited_async(reader, MAX_FRAME_BYTES).await
}

async fn execute_direct(
    sender: super::direct::mft::DirectRequestSender,
    operation: DirectOperation,
) -> io::Result<DirectResult> {
    sender.verify().await?;
    let result = match operation {
        DirectOperation::Verify => DirectResult::Verified,
        DirectOperation::Page {
            directory,
            cursor,
            max_work,
            limit,
        } => DirectResult::Page {
            page: sender.page(directory, cursor, max_work, limit).await?,
        },
        DirectOperation::Scan { max_work, limit } => DirectResult::Scan {
            entries: sender.scan_next(max_work, limit).await?,
        },
        DirectOperation::Follow { limit } => DirectResult::Scan {
            entries: sender.follow_next(limit).await?,
        },
        DirectOperation::Updates { limit } => DirectResult::Updates {
            directories: sender.directory_updates(limit).await?,
        },
        DirectOperation::Lookup { id } => DirectResult::Lookup {
            observation: sender.lookup(id).await?.into(),
        },
    };
    sender.verify().await?;
    Ok(result)
}

async fn execute_shared_direct(
    sender: super::direct::mft::DirectRequestSender,
    operation: DirectOperation,
    feed: std::sync::Arc<tokio::sync::Mutex<SharedDirectCursor>>,
) -> io::Result<DirectResult> {
    sender.verify().await?;
    let result = {
        let mut feed = feed.lock().await;
        match operation {
            DirectOperation::Scan { max_work, limit } if (1..=65_536).contains(&max_work) => {
                DirectResult::Scan {
                    entries: feed.scan(limit).await?,
                }
            }
            DirectOperation::Follow { limit } => DirectResult::Scan {
                entries: feed.scan(limit).await?,
            },
            DirectOperation::Updates { limit } => DirectResult::Updates {
                directories: feed.updates(limit)?,
            },
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid shared direct operation",
                ));
            }
        }
    };
    sender.verify().await?;
    Ok(result)
}

async fn read_limited_async<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    max_bytes: usize,
) -> io::Result<Envelope<T>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header).await?;
    let len = frame_length(header)?;
    if len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local bridge request too large",
        ));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    decode(&bytes)
}

/// Serve one already authenticated local connection. The reader queue and
/// outstanding forced scans are bounded; a slow writer is disconnected.
pub async fn serve_indexer<S>(
    stream: S,
    control: std::sync::Arc<dyn IndexerControl>,
    instance: String,
    previews: tokio::sync::watch::Receiver<PreviewUpdates>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_indexer_with_progress(stream, control, instance, previews, None).await
}

pub async fn serve_indexer_with_progress<S>(
    stream: S,
    control: std::sync::Arc<dyn IndexerControl>,
    instance: String,
    previews: tokio::sync::watch::Receiver<PreviewUpdates>,
    progress: Option<
        tokio::sync::watch::Receiver<
            std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<super::Progress>>,
        >,
    >,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_indexer_with_leases(
        stream,
        control,
        instance,
        previews,
        progress,
        std::sync::Arc::new(scan_lease::ScanLeases::default()),
    )
    .await
}

async fn serve_indexer_with_leases<S>(
    stream: S,
    control: std::sync::Arc<dyn IndexerControl>,
    instance: String,
    mut previews: tokio::sync::watch::Receiver<PreviewUpdates>,
    mut progress: Option<
        tokio::sync::watch::Receiver<
            std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<super::Progress>>,
        >,
    >,
    leases: std::sync::Arc<scan_lease::ScanLeases>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use futures_util::{StreamExt, stream::FuturesUnordered};
    use std::{collections::BTreeSet, time::Duration};

    let mut validity = SessionFence::default();
    validity.attach(instance.clone())?;
    struct OwnerGuard {
        leases: std::sync::Arc<scan_lease::ScanLeases>,
        owner: u64,
    }
    impl Drop for OwnerGuard {
        fn drop(&mut self) {
            self.leases.release_owner(self.owner);
        }
    }
    let owner = leases.owner()?;
    let _owner = OwnerGuard {
        leases: leases.clone(),
        owner,
    };
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (incoming, mut requests) =
        tokio::sync::mpsc::channel::<io::Result<Envelope<Request>>>(MAX_PENDING);
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _read_task = AbortOnDrop(tokio::spawn(async move {
        loop {
            let result = read_limited_async::<Request>(&mut reader, MAX_REQUEST_BYTES).await;
            let done = result.is_err();
            if incoming.send(result).await.is_err() || done {
                break;
            }
        }
    }));
    async fn send_body(writer: &mut (impl AsyncWrite + Unpin), body: &[u8]) -> io::Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            writer.write_all(&(body.len() as u32).to_be_bytes()).await?;
            writer.write_all(body).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "local bridge writer timed out"))?
    }
    async fn send(
        writer: &mut (impl AsyncWrite + Unpin),
        id: u64,
        message: Response,
    ) -> io::Result<()> {
        let body = encode(id, message)?;
        send_body(writer, &body).await
    }
    async {
        let roots = control.roots().into_iter().map(|root| RootRequest { root }).collect();
        send(&mut writer, 0, Response::Hello { instance: instance.clone(), roots: Some(roots), reconcile: true }).await?;
        // A server may connect after a scan has already started. Deliver the
        // current state immediately instead of waiting for another update.
        previews.mark_changed();
        if let Some(receiver) = &mut progress { receiver.mark_changed(); }
        let mut active = BTreeSet::new();
        let mut completions = FuturesUnordered::new();
        let mut reconciliations = FuturesUnordered::new();
        let mut pages = FuturesUnordered::new();
        let mut direct = FuturesUnordered::new();
        let mut restarts = FuturesUnordered::new();
        let mut direct_only = false;
        let mut last_preview = BTreeMap::<std::path::PathBuf, (u64, crate::index::Revision)>::new();
        let mut last_sequences = BTreeMap::<std::path::PathBuf, u64>::new();
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else { return Ok(()); };
                    let request = request?;
                    if request.id == 0 || active.contains(&request.id) {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid or duplicate bridge request ID"));
                    }
                    match request.message {
                        Request::Roots => {
                            let roots = control.roots().into_iter().map(|root| RootRequest { root }).collect();
                            send(&mut writer, request.id, Response::Roots { roots }).await?;
                        }
                        Request::DirectRoots => {
                            direct_only = true;
                            let configured = control.roots();
                            let roots = control.direct_roots();
                            if roots.len() > super::direct::mft::MAX_DIRECT_ROOTS
                                || roots.iter().any(|root| !configured.contains(&root.root)
                                    || root.instance.len() != 32
                                    || !root.instance.bytes().all(|byte| byte.is_ascii_hexdigit()))
                            {
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid direct source advertisement"));
                            }
                            send(&mut writer, request.id, Response::DirectRoots { roots }).await?;
                        }
                        Request::ClaimScan { root, instance: source_instance } => {
                            let source = control.direct_source(&root.root);
                            let claim = if control.roots().contains(&root.root)
                                && source.as_ref().is_some_and(|source| source.instance == source_instance
                                    && source.sender.startup_status().restart_admissible()
                                    && source.sender.startup_status().continuity != super::direct::mft::DirectContinuity::Unknown)
                            { leases.claim(owner, &root.root, &source_instance) }
                            else { Err(io::Error::new(io::ErrorKind::NotFound, "direct source unavailable")) };
                            let (token, error) = match claim { Ok(token) => (Some(token), None), Err(error) => (None, Some(error.to_string())) };
                            send(&mut writer, request.id, Response::ScanClaim { token, error }).await?;
                        }
                        Request::RecoverScan { root, instance: source_instance } => {
                            let allowed = control.roots().contains(&root.root)
                                && control.direct_source(&root.root).is_some_and(|source| source.instance == source_instance
                                    && source.sender.startup_status().restart_admissible()
                                    && source.sender.startup_status().continuity != super::direct::mft::DirectContinuity::Unknown);
                            let recovery = if allowed { leases.recover(owner, &root.root, &source_instance) }
                                else { Err(io::Error::new(io::ErrorKind::NotFound, "direct source unavailable")) };
                            let (token, error) = match recovery { Ok(token) => (Some(token), None), Err(error) => (None, Some(error.to_string())) };
                            send(&mut writer, request.id, Response::ScanClaim { token, error }).await?;
                        }
                        Request::RestartDirect { root, instance: source_instance, lease } => {
                            #[cfg(test)]
                            control.observe_restart_frame();
                            direct_only = true;
                            let allowed = active.len() < MAX_PENDING
                                && control.roots().contains(&root.root)
                                && control.direct_source(&root.root).is_some_and(|source| source.instance == source_instance)
                                && leases.may_restart(&root.root, &source_instance, lease.as_ref());
                            let reservation = if allowed && control.shared_direct_feed() {
                                control.reserve_direct_restart(&root.root, &source_instance).and_then(|reservation| reservation.ok_or_else(|| io::Error::other("direct restart reservation unavailable"))).map(Some)
                            } else if allowed { Ok(None) }
                                else { Err(io::Error::new(io::ErrorKind::PermissionDenied, "direct restart unavailable")) };
                            let restart = reservation.and_then(|reservation| control.restart_direct(&root.root, &source_instance).map(|receiver| (receiver, reservation)));
                            match restart {
                                Ok((receiver, reservation)) => {
                                    active.insert(request.id);
                                    restarts.push(async move { (request.id, root.root, source_instance, receiver.await, reservation) });
                                }
                                Err(_) => send(&mut writer, request.id, Response::DirectRestart { instance: None, error: Some("direct restart unavailable".into()) }).await?,
                            }
                        }
                        Request::Refresh { root } => {
                            send(&mut writer, request.id, Response::Refresh { reply: control.refresh(&root.root) }).await?;
                        }
                        Request::Force { root } => {
                            if active.len() >= MAX_PENDING {
                                send(&mut writer, request.id, Response::Force { generation: None }).await?;
                                continue;
                            }
                            let (completion, completed) = tokio::sync::oneshot::channel();
                            let generation = control.force(&root.root, completion);
                            send(&mut writer, request.id, Response::Force { generation }).await?;
                            if let Some(generation) = generation {
                                active.insert(request.id);
                                completions.push(async move { (request.id, generation, completed.await) });
                            }
                        }
                        Request::Reconcile { root, path } => {
                            let allowed = active.len() < MAX_PENDING
                                && control.roots().contains(&root.root)
                                && path.as_ref().is_none_or(|path| super::mutation_path_in_scope(&root.root, path));
                            let (completion, completed) = tokio::sync::oneshot::channel();
                            let accepted = allowed && control.reconcile(&root.root, path.as_deref(), completion);
                            send(&mut writer, request.id, Response::Reconcile { accepted }).await?;
                            if accepted {
                                active.insert(request.id);
                                reconciliations.push(async move { (request.id, completed.await) });
                            }
                        }
                        Request::PreviewPage { request: page_request } => {
                            let registry = previews.borrow().values().next().map(|update| update.registry.clone());
                            if active.len() >= MAX_PENDING
                                || page_request.instance != instance
                                || !control.roots().contains(&page_request.root)
                                || registry.is_none()
                            {
                                send(&mut writer, request.id, Response::PreviewPage { page: None, error: Some("preview unavailable".into()) }).await?;
                                continue;
                            }
                            active.insert(request.id);
                            let registry = registry.expect("checked above");
                            pages.push(async move {
                                let id = request.id;
                                let revision = page_request.revision;
                                let result = tokio::task::spawn_blocking(move || registry.directory(&page_request)).await;
                                let page = match result {
                                    Ok(Ok(Some(page))) => Some(super::PreviewDirectoryPage {
                                        ancestors: page.ancestors,
                                        page: super::DirectoryPage {
                                            watermark: revision, reference_at: page.reference_at,
                                            directory: page.directory, children: page.children,
                                            next: page.next, previous: page.previous,
                                        },
                                    }),
                                    _ => None,
                                };
                                (id, page)
                            });
                        }
                        Request::Direct { root, instance: source_instance, operation, lease } => {
                            // Direct proxy calls use a dedicated connection;
                            // do not stream unrelated preview events into it.
                            direct_only = true;
                            let source = control.direct_source(&root.root);
                            let scan = matches!(&operation, DirectOperation::Scan { .. } | DirectOperation::Follow { .. });
                            let needs_lease = scan || matches!(&operation, DirectOperation::Updates { .. });
                            let valid_source = active.len() < MAX_PENDING && control.roots().contains(&root.root)
                                && source_instance.len() == 32 && source_instance.bytes().all(|byte| byte.is_ascii_hexdigit())
                                && source.as_ref().is_some_and(|source| source.instance == source_instance);
                            let cancellation = if needs_lease && valid_source {
                                lease.as_ref().and_then(|token| leases.admit(&root.root, &source_instance, token, scan))
                            } else { None };
                            if !valid_source
                                || (needs_lease && cancellation.is_none())
                            {
                                send(&mut writer, request.id, Response::Direct { result: None, error: Some("direct source unavailable".into()) }).await?;
                                continue;
                            }
                            let feed = if needs_lease && control.shared_direct_feed() {
                                match leases.feed(&root.root, &source_instance, lease.as_ref().expect("checked lease"), || control.direct_feed(&root.root, &source_instance)) {
                                    Ok(feed) => Some(feed),
                                    Err(_) => {
                                        send(&mut writer, request.id, Response::Direct { result: None, error: Some("direct feed unavailable".into()) }).await?;
                                        continue;
                                    }
                                }
                            } else { None };
                            active.insert(request.id);
                            let source = source.expect("checked above");
                            direct.push(async move {
                                let result = if let Some(cancelled) = &cancellation {
                                    tokio::select! {
                                        result = async {
                                            match feed {
                                                Some(feed) => execute_shared_direct(source.sender, operation, feed).await,
                                                None => execute_direct(source.sender, operation).await,
                                            }
                                        } => result,
                                        _ = async { while !cancelled.load(std::sync::atomic::Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(25)).await; } } => Err(io::Error::from(io::ErrorKind::Interrupted)),
                                    }
                                } else { execute_direct(source.sender, operation).await };
                                (request.id, root.root, source_instance, cancellation, result)
                            });
                        }
                    }
                }
                Some((id, root, source_instance, cancellation, result)) = direct.next(), if !direct.is_empty() => {
                    active.remove(&id);
                    let still_current = control.roots().contains(&root)
                        && control.direct_source(&root).is_some_and(|source| source.instance == source_instance)
                        && cancellation.as_ref().is_none_or(|cancelled| !cancelled.load(std::sync::atomic::Ordering::Acquire));
                    let (result, error) = if !still_current {
                        (None, Some("direct source changed or request failed".into()))
                    } else {
                        match result {
                            Ok(value) => (Some(value), None),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (None, Some(DIRECT_BUSY_RESPONSE.into())),
                            Err(_) => (None, Some("direct source changed or request failed".into())),
                        }
                    };
                    let reply = Response::Direct { result, error };
                    if encode(id, &reply).is_err() {
                        send(&mut writer, id, Response::Direct { result: None, error: Some("direct reply exceeds the bridge size limit".into()) }).await?;
                    } else { send(&mut writer, id, reply).await?; }
                }
                Some((id, root, previous, result, mut reservation)) = restarts.next(), if !restarts.is_empty() => {
                    active.remove(&id);
                    let mut replacement = result.ok().and_then(Result::ok).filter(|replacement| {
                        replacement != &previous && replacement.len() == 32
                            && replacement.bytes().all(|byte| byte.is_ascii_hexdigit())
                            && control.roots().contains(&root)
                            && control.direct_source(&root).is_some_and(|source| source.instance == *replacement)
                    });
                    if let (Some(instance), Some(reservation)) = (replacement.as_ref(), reservation.as_mut())
                        && reservation.mark_ready(instance).is_err()
                    {
                        replacement = None;
                    }
                    let error = replacement.is_none().then(|| "direct restart failed or source changed".into());
                    send(&mut writer, id, Response::DirectRestart { instance: replacement, error }).await?;
                }
                Some((id, generation, completed)) = completions.next(), if !completions.is_empty() => {
                    active.remove(&id);
                    let error = match completed {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error),
                        Err(_) => Some("indexer stopped before refresh completed".into()),
                    };
                    send(&mut writer, id, Response::Completed { generation, error }).await?;
                }
                Some((id, completed)) = reconciliations.next(), if !reconciliations.is_empty() => {
                    active.remove(&id);
                    let error = match completed {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error),
                        Err(_) => Some("indexer stopped before reconciliation completed".into()),
                    };
                    send(&mut writer, id, Response::Reconciled { error }).await?;
                }
                Some((id, page)) = pages.next(), if !pages.is_empty() => {
                    active.remove(&id);
                    let error = page.is_none().then(|| "preview changed or is unavailable".into());
                    let reply = Response::PreviewPage { page, error };
                    if encode(id, &reply).is_err() {
                        send(&mut writer, id, Response::PreviewPage { page: None, error: Some("preview page exceeds the bridge size limit; use a smaller page".into()) }).await?;
                    } else {
                        send(&mut writer, id, reply).await?;
                    }
                }
                changed = async {
                    match &mut progress {
                        Some(receiver) => receiver.changed().await,
                        None => std::future::pending().await,
                    }
                }, if !direct_only => {
                    if changed.is_err() { progress = None; }
                    else if let Some(snapshot) = progress.as_mut().map(|receiver| receiver.borrow_and_update().clone()) {
                        let roots: Vec<_> = snapshot.values().map(|item| (**item).clone()).collect();
                        if !roots.is_empty() {
                            send(&mut writer, 0, Response::Event { event: Box::new(StreamEvent::Progress { roots }) }).await?;
                        }
                    }
                }
                changed = previews.changed(), if !direct_only => {
                    if changed.is_err() { return Ok(()); }
                    let updates = previews.borrow_and_update().clone();
                    for (root, update) in updates {
                        if last_sequences.get(&root) == Some(&update.sequence) { continue; }
                        last_sequences.insert(root.clone(), update.sequence);
                        if let Some((old, base)) = last_preview.get(&root).copied()
                            && old != update.generation
                        {
                            let event = StreamEvent::Preview { generation: old, instance: instance.clone(), base, root: root.clone(), snapshot: None, paged: None, problem: None };
                            send(&mut writer, 0, Response::Event { event: Box::new(event) }).await?;
                            last_preview.remove(&root);
                        }
                        let event = match &update.preview {
                            crate::daemon::Preview::Snapshot { generation, base, snapshot, .. } => {
                                last_preview.insert(root.clone(), (*generation, *base));
                                Some(StreamEvent::Preview { generation: *generation, instance: instance.clone(), base: *base, root: root.clone(), snapshot: Some(Box::new(super::SnapshotData::from_snapshot(snapshot.clone(), None, Vec::new()))), paged: None, problem: None })
                            }
                            crate::daemon::Preview::Failed { generation, base, message, .. } => {
                                last_preview.insert(root.clone(), (*generation, *base));
                                Some(StreamEvent::Preview { generation: *generation, instance: instance.clone(), base: *base, root: root.clone(), snapshot: None, paged: None, problem: Some(message.clone()) })
                            }
                            crate::daemon::Preview::Clear { generation } => {
                                last_preview.remove(&root).map(|(_, base)| StreamEvent::Preview { generation: *generation, instance: instance.clone(), base, root: root.clone(), snapshot: None, paged: None, problem: None })
                            }
                            crate::daemon::Preview::Paged(handle) => {
                                last_preview.insert(root.clone(), (handle.generation, handle.base));
                                Some(StreamEvent::Preview { generation: handle.generation, instance: instance.clone(), base: handle.base, root: root.clone(), snapshot: None, paged: Some(super::PreviewDescriptor { epoch: handle.epoch, revision: handle.revision, files_sized: handle.files_sized, files_found: handle.files_found, discovery_complete: handle.discovery_complete }), problem: None })
                            }
                            crate::daemon::Preview::RemotePaged { .. } => None,
                        };
                        if let Some(event) = event {
                            let fallback = match &event {
                                StreamEvent::Preview { generation, base, root, .. } => StreamEvent::Preview {
                                    generation: *generation, instance: instance.clone(), base: *base, root: root.clone(),
                                    snapshot: None, paged: None, problem: Some("Live preview exceeds the local bridge message limit".into()),
                                },
                                _ => unreachable!("bridge preview event"),
                            };
                            let reply = Response::Event { event: Box::new(event) };
                            match encode(0, &reply) {
                                Ok(body) => send_body(&mut writer, &body).await?,
                                Err(_) => send(&mut writer, 0, Response::Event { event: Box::new(fallback) }).await?,
                            }
                        }
                    }
                }
            }
        }
    }.await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bridge_restart_disconnect_releases_unready_reservation() {
        use std::sync::{Arc, Mutex};
        struct Control {
            root: std::path::PathBuf,
            api: super::super::Api,
            pending: Mutex<Option<tokio::sync::oneshot::Sender<io::Result<String>>>>,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &std::path::Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(
                &self,
                _: &std::path::Path,
                _: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &std::path::Path) -> Option<DirectSource> {
                self.api.bridge_direct_source(root)
            }
            fn shared_direct_feed(&self) -> bool {
                true
            }
            fn reserve_direct_restart(
                &self,
                root: &std::path::Path,
                instance: &str,
            ) -> io::Result<Option<super::super::BridgeDirectReservation>> {
                self.api.reserve_bridge_direct(root, instance).map(Some)
            }
            fn restart_direct(
                &self,
                _: &std::path::Path,
                _: &str,
            ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
                let (send, receive) = tokio::sync::oneshot::channel();
                *self.pending.lock().unwrap() = Some(send);
                Ok(receive)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = crate::index::Index::open(root.join("index.sqlite")).unwrap();
        struct NoRoots;
        impl super::super::Refresh for NoRoots {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &std::path::Path) -> RefreshReply {
                RefreshReply::Busy
            }
        }
        let api = super::super::Api::new(index, Arc::new(NoRoots)).unwrap();
        let (sender, _requests) = super::super::direct::mft::direct_request_channel(1).unwrap();
        sender.mark_test_observed();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let control = Arc::new(Control {
            root: root.clone(),
            api: api.clone(),
            pending: Mutex::new(None),
        });
        let (_publisher, previews) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(65536);
        let task = tokio::spawn(serve_indexer(
            server,
            control.clone(),
            "a".repeat(32),
            previews,
        ));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        write_frame_async(
            &mut client,
            1,
            Request::ClaimScan {
                root: RootRequest { root: root.clone() },
                instance: instance.clone(),
            },
        )
        .await
        .unwrap();
        let Response::ScanClaim {
            token: Some(token),
            error: None,
        } = read_frame_async::<Response>(&mut client)
            .await
            .unwrap()
            .message
        else {
            panic!("claim failed")
        };
        write_frame_async(
            &mut client,
            2,
            Request::RestartDirect {
                root: RootRequest { root: root.clone() },
                instance: instance.clone(),
                lease: Some(token),
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while control.pending.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(api.reserve_bridge_direct(&root, &instance).is_err());
        drop(client);
        let _ = task.await.unwrap();
        assert!(api.reserve_bridge_direct(&root, &instance).is_ok());
    }

    #[tokio::test]
    async fn shared_feed_scan_uses_lease_across_request_connections() {
        use crate::api::{
            direct::live::DirectLiveEvent,
            direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage},
        };
        use std::{
            ops::ControlFlow,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };
        struct Source(Arc<AtomicUsize>);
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
                self.0.fetch_add(1, Ordering::AcqRel);
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                unreachable!()
            }
        }
        struct Control {
            root: std::path::PathBuf,
            source: DirectSource,
            events: tokio::sync::broadcast::Sender<Arc<DirectLiveEvent>>,
            terminal: tokio::sync::watch::Sender<Option<Arc<DirectLiveEvent>>>,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &std::path::Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(
                &self,
                _: &std::path::Path,
                _: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &std::path::Path) -> Option<DirectSource> {
                (root == self.root).then(|| self.source.clone())
            }
            fn shared_direct_feed(&self) -> bool {
                true
            }
            fn direct_feed(
                &self,
                root: &std::path::Path,
                instance: &str,
            ) -> io::Result<Option<DirectFeed>> {
                Ok((root == self.root && instance == self.source.instance)
                    .then(|| DirectFeed::new(self.events.subscribe(), self.terminal.subscribe())))
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        let source_scans = scans.clone();
        let (sender, worker) = mft::spawn_direct_worker(4, move |requests| {
            mft::serve_direct_requests(&mut Source(source_scans), requests);
            Ok(())
        })
        .unwrap();
        sender.mark_test_observed();
        let (events, _) = tokio::sync::broadcast::channel(8);
        let (terminal, _) = tokio::sync::watch::channel(None);
        let control = Arc::new(Control {
            root: root.clone(),
            source: DirectSource {
                instance: "b".repeat(32),
                sender: sender.clone(),
            },
            events,
            terminal,
        });
        let leases = Arc::new(scan_lease::ScanLeases::default());
        let (_publisher, previews) = PreviewPublisher::channel();
        let (mut owner_client, owner_server) = tokio::io::duplex(65536);
        let owner = tokio::spawn(serve_indexer_with_leases(
            owner_server,
            control.clone(),
            "a".repeat(32),
            previews.clone(),
            None,
            leases.clone(),
        ));
        let _ = read_frame_async::<Response>(&mut owner_client)
            .await
            .unwrap();
        write_frame_async(
            &mut owner_client,
            1,
            Request::ClaimScan {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
            },
        )
        .await
        .unwrap();
        let Response::ScanClaim {
            token: Some(token),
            error: None,
        } = read_frame_async::<Response>(&mut owner_client)
            .await
            .unwrap()
            .message
        else {
            panic!("claim failed")
        };
        let (mut request_client, request_server) = tokio::io::duplex(65536);
        let request = tokio::spawn(serve_indexer_with_leases(
            request_server,
            control.clone(),
            "a".repeat(32),
            previews,
            None,
            leases,
        ));
        let _ = read_frame_async::<Response>(&mut request_client)
            .await
            .unwrap();
        write_frame_async(
            &mut request_client,
            2,
            Request::Direct {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
                operation: DirectOperation::Scan {
                    max_work: 1,
                    limit: 2,
                },
                lease: Some(token.clone()),
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while control.events.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let directory = DirectoryProgress {
            id: crate::snapshot::EntryId(1),
            descendants: crate::snapshot::Counts {
                files: 0,
                directories: 0,
            },
            subtree_bytes: crate::snapshot::ByteSizes {
                apparent: crate::snapshot::Bytes::Unknown,
                allocated: crate::snapshot::Bytes::Unknown,
            },
        };
        control
            .events
            .send(Arc::new(DirectLiveEvent::Batch {
                sequence: 1,
                entries: Vec::new(),
                directories: vec![directory],
            }))
            .unwrap();
        assert!(
            matches!(read_frame_async::<Response>(&mut request_client).await.unwrap().message, Response::Direct { result: Some(DirectResult::Scan { entries: Some(entries) }), error: None } if entries.is_empty())
        );
        write_frame_async(
            &mut request_client,
            3,
            Request::Direct {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
                operation: DirectOperation::Updates { limit: 2 },
                lease: Some(token),
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(read_frame_async::<Response>(&mut request_client).await.unwrap().message, Response::Direct { result: Some(DirectResult::Updates { directories }), error: None } if directories.len() == 1)
        );
        assert_eq!(scans.load(Ordering::Acquire), 0);
        owner.abort();
        request.abort();
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn direct_requests_are_bounded_and_fenced_to_the_source() {
        use crate::api::direct::mft::{DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };
        struct Source {
            root: std::path::PathBuf,
            valid: Arc<AtomicBool>,
            entered: Arc<AtomicBool>,
            cancelled: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                if self.valid.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(io::Error::other("changed"))
                }
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                stop: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                self.entered.store(true, Ordering::Release);
                while !self.release.load(Ordering::Acquire) && stop().is_continue() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                if self.release.load(Ordering::Acquire) {
                    return Ok(QueryPage {
                        entries: Vec::new(),
                        next: None,
                    });
                }
                self.cancelled.store(true, Ordering::Release);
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
                Ok(crate::scan::Observation {
                    path: self.root.join("child"),
                    kind: crate::snapshot::EntryKind::File,
                    object: None,
                    links: None,
                    bytes: crate::snapshot::ByteSizes {
                        apparent: crate::snapshot::Bytes::Known(1),
                        allocated: crate::snapshot::Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        struct Control {
            root: std::path::PathBuf,
            source: std::sync::Mutex<DirectSource>,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &std::path::Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(
                &self,
                _: &std::path::Path,
                _: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &std::path::Path) -> Option<DirectSource> {
                (root == self.root).then(|| self.source.lock().unwrap().clone())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let (sender, worker) = crate::api::direct::mft::spawn_direct_worker(2, {
            let root = root.clone();
            let valid = valid.clone();
            let entered = entered.clone();
            let cancelled = cancelled.clone();
            let release = release.clone();
            move |requests| {
                crate::api::direct::mft::serve_direct_requests(
                    &mut Source {
                        root,
                        valid,
                        entered,
                        cancelled,
                        release,
                    },
                    requests,
                );
                Ok(())
            }
        })
        .unwrap();
        sender.mark_test_observed();
        let source = DirectSource {
            instance: "b".repeat(32),
            sender: sender.clone(),
        };
        let (_publisher, previews) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(65536);
        let control = Arc::new(Control {
            root: root.clone(),
            source: std::sync::Mutex::new(source),
        });
        let task = tokio::spawn(serve_indexer(
            server,
            control.clone(),
            "a".repeat(32),
            previews,
        ));
        let _hello = read_frame_async::<Response>(&mut client).await.unwrap();
        write_frame_async(
            &mut client,
            10,
            Request::ClaimScan {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
            },
        )
        .await
        .unwrap();
        let Response::ScanClaim {
            token: Some(lease),
            error: None,
        } = read_frame_async::<Response>(&mut client)
            .await
            .unwrap()
            .message
        else {
            panic!("scan claim failed")
        };
        assert!(!sender.traversal_finished());
        for (id, instance, operation, success) in [
            (1, "b".repeat(32), DirectOperation::Verify, true),
            (2, "b".repeat(32), DirectOperation::Lookup { id: 1 }, true),
            (
                3,
                "b".repeat(32),
                DirectOperation::Page {
                    directory: 1,
                    cursor: None,
                    max_work: 0,
                    limit: 1,
                },
                false,
            ),
            (4, "c".repeat(32), DirectOperation::Verify, false),
            (
                8,
                "b".repeat(32),
                DirectOperation::Scan {
                    max_work: 1,
                    limit: 1,
                },
                true,
            ),
            (
                9,
                "b".repeat(32),
                DirectOperation::Updates { limit: 1 },
                true,
            ),
        ] {
            write_frame_async(
                &mut client,
                id,
                Request::Direct {
                    root: RootRequest { root: root.clone() },
                    instance,
                    operation,
                    lease: Some(lease.clone()),
                },
            )
            .await
            .unwrap();
            let response = read_frame_async::<Response>(&mut client).await.unwrap();
            assert_eq!(response.id, id);
            assert!(
                matches!(response.message, Response::Direct { result: Some(_), error: None } if success)
                    || matches!(response.message, Response::Direct { result: None, error: Some(_) } if !success)
            );
        }
        assert!(sender.traversal_finished());
        valid.store(false, Ordering::Release);
        write_frame_async(
            &mut client,
            5,
            Request::Direct {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
                operation: DirectOperation::Verify,
                lease: Some(lease.clone()),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Direct {
                result: None,
                error: Some(_)
            }
        ));
        valid.store(true, Ordering::Release);
        write_frame_async(
            &mut client,
            6,
            Request::Direct {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
                lease: Some(lease.clone()),
                operation: DirectOperation::Page {
                    directory: 1,
                    cursor: None,
                    max_work: 1,
                    limit: 1,
                },
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        control.source.lock().unwrap().instance = "c".repeat(32);
        release.store(true, Ordering::Release);
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Direct {
                result: None,
                error: Some(_)
            }
        ));
        control.source.lock().unwrap().instance = "b".repeat(32);
        entered.store(false, Ordering::Release);
        release.store(false, Ordering::Release);
        write_frame_async(
            &mut client,
            7,
            Request::Direct {
                root: RootRequest { root },
                instance: "b".repeat(32),
                lease: Some(lease),
                operation: DirectOperation::Page {
                    directory: 1,
                    cursor: None,
                    max_work: 1,
                    limit: 1,
                },
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(client);
        let _ = task.await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn direct_restart_requires_owner_and_returns_current_generation() {
        struct Control {
            root: std::path::PathBuf,
            source: std::sync::Mutex<DirectSource>,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &std::path::Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(
                &self,
                _: &std::path::Path,
                _: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &std::path::Path) -> Option<DirectSource> {
                (root == self.root).then(|| self.source.lock().unwrap().clone())
            }
            fn restart_direct(
                &self,
                _: &std::path::Path,
                instance: &str,
            ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
                let mut source = self.source.lock().unwrap();
                if source.instance != instance {
                    return Err(io::ErrorKind::NotFound.into());
                }
                source.instance = "c".repeat(32);
                let (send, receive) = tokio::sync::oneshot::channel();
                send.send(Ok(source.instance.clone())).unwrap();
                Ok(receive)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let (sender, _receiver) = crate::api::direct::mft::direct_request_channel(2).unwrap();
        sender.mark_test_observed();
        let control = std::sync::Arc::new(Control {
            root: root.clone(),
            source: std::sync::Mutex::new(DirectSource {
                instance: "b".repeat(32),
                sender,
            }),
        });
        let (_publisher, previews) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(65536);
        let task = tokio::spawn(serve_indexer(server, control, "a".repeat(32), previews));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        write_frame_async(
            &mut client,
            1,
            Request::ClaimScan {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
            },
        )
        .await
        .unwrap();
        let Response::ScanClaim {
            token: Some(token),
            error: None,
        } = read_frame_async::<Response>(&mut client)
            .await
            .unwrap()
            .message
        else {
            panic!("claim failed")
        };
        write_frame_async(
            &mut client,
            2,
            Request::RestartDirect {
                root: RootRequest { root: root.clone() },
                instance: "b".repeat(32),
                lease: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::DirectRestart {
                instance: None,
                error: Some(_)
            }
        ));
        write_frame_async(
            &mut client,
            3,
            Request::RestartDirect {
                root: RootRequest { root },
                instance: "b".repeat(32),
                lease: Some(token),
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(read_frame_async::<Response>(&mut client).await.unwrap().message, Response::DirectRestart { instance: Some(instance), error: None } if instance == "c".repeat(32))
        );
        drop(client);
        let _ = task.await;
    }

    #[cfg(unix)]
    #[test]
    fn direct_lookup_preserves_non_utf8_native_paths() {
        use std::os::unix::ffi::OsStringExt;
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/\xff".to_vec()));
        let observation = crate::scan::Observation {
            path: path.clone(),
            kind: crate::snapshot::EntryKind::File,
            object: None,
            links: None,
            bytes: crate::snapshot::ByteSizes {
                apparent: crate::snapshot::Bytes::Known(0),
                allocated: crate::snapshot::Bytes::Unknown,
            },
            observed_at: std::time::SystemTime::UNIX_EPOCH,
            modified_at: None,
            created_at: None,
        };
        let bytes = encode(
            1,
            Response::Direct {
                result: Some(DirectResult::Lookup {
                    observation: observation.into(),
                }),
                error: None,
            },
        )
        .unwrap();
        let decoded: Envelope<Response> = decode(&bytes).unwrap();
        let Response::Direct {
            result: Some(DirectResult::Lookup { observation }),
            ..
        } = decoded.message
        else {
            panic!("wrong direct response")
        };
        assert_eq!(observation.path, path);
    }

    #[tokio::test]
    async fn paged_preview_crosses_bridge_and_closes_on_clear() {
        struct Root(std::path::PathBuf);
        impl IndexerControl for Root {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                vec![self.0.clone()]
            }
            fn refresh(&self, _: &std::path::Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(
                &self,
                _: &std::path::Path,
                _: super::super::ReconcileCompletion,
            ) -> Option<u64> {
                None
            }
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut builder = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let observation = crate::scan::Observation {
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
            .accept(crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
        let handle = builder.publish(9, crate::index::Revision(0)).unwrap();
        let request = super::super::PreviewDirectoryRequest {
            instance: "a".repeat(32),
            root: root.clone(),
            generation: 9,
            epoch: handle.epoch,
            revision: handle.revision,
            directory: None,
            after: None,
            before: None,
            limit: 1,
        };
        let (publisher, receiver) = PreviewPublisher::channel();
        publisher.publish(crate::daemon::Preview::Paged(handle));
        let (mut client, server) = tokio::io::duplex(65536);
        let worker = tokio::spawn(serve_indexer(
            server,
            std::sync::Arc::new(Root(root.clone())),
            "a".repeat(32),
            receiver,
        ));
        let _hello = read_frame_async::<Response>(&mut client).await.unwrap();
        let event = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(event.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { paged: Some(_), .. }))
        );
        write_frame_async(
            &mut client,
            1,
            Request::PreviewPage {
                request: request.clone(),
            },
        )
        .await
        .unwrap();
        let page = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(page.message, Response::PreviewPage { page: Some(page), error: None } if page.page.directory.entry.path == root)
        );
        let child = crate::scan::Observation {
            path: root.join("child"),
            kind: crate::snapshot::EntryKind::File,
            ..observation.clone()
        };
        builder
            .accept(crate::scan::ScanEvent::Observed(&child))
            .unwrap();
        let newer = builder.publish(9, crate::index::Revision(0)).unwrap();
        assert!(newer.revision > request.revision);
        publisher.publish(crate::daemon::Preview::Paged(newer));
        let _newer = read_frame_async::<Response>(&mut client).await.unwrap();
        write_frame_async(
            &mut client,
            2,
            Request::PreviewPage {
                request: request.clone(),
            },
        )
        .await
        .unwrap();
        let previous = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(previous.message, Response::PreviewPage { page: Some(page), error: None }
            if page.page.watermark == request.revision && page.page.children.is_empty())
        );
        publisher.publish(crate::daemon::Preview::Clear { generation: 9 });
        let _clear = read_frame_async::<Response>(&mut client).await.unwrap();
        write_frame_async(&mut client, 3, Request::PreviewPage { request })
            .await
            .unwrap();
        let stale = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(matches!(
            stale.message,
            Response::PreviewPage {
                page: None,
                error: Some(_)
            }
        ));
        worker.abort();
    }

    struct FakeIndexer(std::sync::Mutex<Option<super::super::ReconcileCompletion>>);

    impl IndexerControl for FakeIndexer {
        fn roots(&self) -> Vec<std::path::PathBuf> {
            vec!["/fixture".into()]
        }
        fn refresh(&self, _: &std::path::Path) -> RefreshReply {
            RefreshReply::Queued
        }
        fn force(
            &self,
            _: &std::path::Path,
            completion: super::super::ReconcileCompletion,
        ) -> Option<u64> {
            *self.0.lock().unwrap() = Some(completion);
            Some(9)
        }
    }

    #[tokio::test]
    async fn indexer_session_delivers_admission_then_completion() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (previews, receiver) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(256);
        let worker = tokio::spawn(serve_indexer(
            server,
            control.clone(),
            "a".repeat(32),
            receiver,
        ));
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Hello { .. }
        ));
        write_frame_async(
            &mut client,
            1,
            Request::Force {
                root: RootRequest {
                    root: "/fixture".into(),
                },
            },
        )
        .await
        .unwrap();
        let response = read_frame_async::<Response>(&mut client).await.unwrap();
        assert_eq!(response.id, 1);
        assert!(matches!(
            response.message,
            Response::Force {
                generation: Some(9)
            }
        ));
        control
            .0
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Ok(()))
            .unwrap();
        let response = read_frame_async::<Response>(&mut client).await.unwrap();
        assert_eq!(response.id, 1);
        assert!(matches!(
            response.message,
            Response::Completed {
                generation: 9,
                error: None
            }
        ));
        drop(previews);
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelling_session_closes_the_connection() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (_previews, receiver) = tokio::sync::watch::channel(BTreeMap::new());
        let (mut client, server) = tokio::io::duplex(256);
        let worker = tokio::spawn(serve_indexer(server, control, "a".repeat(32), receiver));
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Hello { .. }
        ));
        worker.abort();
        let _ = worker.await;
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_frame_async::<Response>(&mut client),
        )
        .await
        .unwrap();
        assert!(closed.is_err());
    }

    #[tokio::test]
    async fn indexer_session_rejects_an_oversized_request_before_reading_its_body() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (_previews, receiver) = tokio::sync::watch::channel(BTreeMap::new());
        let (mut client, server) = tokio::io::duplex(256);
        let worker = tokio::spawn(serve_indexer(server, control, "a".repeat(32), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        client
            .write_all(&((MAX_REQUEST_BYTES + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        let error = worker.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn indexer_session_forwards_preview_failure_as_provisional_event() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (previews, receiver) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(1024);
        let instance = "b".repeat(32);
        let worker = tokio::spawn(serve_indexer(server, control, instance.clone(), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        previews.publish(crate::daemon::Preview::Failed {
            generation: 13,
            base: crate::index::Revision(4),
            root: "/fixture".into(),
            message: "scan failed".into(),
        });
        let event = read_frame_async::<Response>(&mut client).await.unwrap();
        assert_eq!(event.id, 0);
        assert!(
            matches!(event.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 13, ref instance, base: crate::index::Revision(4), snapshot: None, problem: Some(_), .. } if instance == &"b".repeat(32)))
        );
        drop(previews);
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn late_indexer_bridge_receives_each_roots_latest_preview() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (publisher, receiver) = PreviewPublisher::channel();
        for (generation, root) in [(1, "/first"), (2, "/second")] {
            publisher.publish(crate::daemon::Preview::Failed {
                generation,
                base: crate::index::Revision(4),
                root: root.into(),
                message: "scan failed".into(),
            });
        }
        let (mut client, server) = tokio::io::duplex(65536);
        let worker = tokio::spawn(serve_indexer(server, control, "a".repeat(32), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        let mut generations = std::collections::BTreeSet::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while generations.len() < 2 {
                if let Response::Event { event } = read_frame_async::<Response>(&mut client)
                    .await
                    .unwrap()
                    .message
                    && let StreamEvent::Preview {
                        generation,
                        problem: Some(_),
                        ..
                    } = *event
                {
                    generations.insert(generation);
                }
            }
        })
        .await
        .expect("bridge omitted an active root");
        assert_eq!(generations, std::collections::BTreeSet::from([1, 2]));
        worker.abort();
    }

    #[tokio::test]
    async fn oversized_preview_reports_error_without_disconnect() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (publisher, receiver) = PreviewPublisher::channel();
        publisher.publish(crate::daemon::Preview::Failed {
            generation: 5,
            base: crate::index::Revision(0),
            root: "/fixture".into(),
            message: "x".repeat(MAX_FRAME_BYTES),
        });
        let (mut client, server) = tokio::io::duplex(65536);
        let worker = tokio::spawn(serve_indexer(server, control, "a".repeat(32), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        let event = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(matches!(event.message, Response::Event { event }
            if matches!(&*event, StreamEvent::Preview { generation: 5, problem: Some(message), .. } if message.contains("message limit"))));
        write_frame_async(&mut client, 1, Request::Roots)
            .await
            .unwrap();
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Roots { .. }
        ));
        worker.abort();
    }

    #[test]
    fn bridge_preview_limit_reports_failure_and_still_allows_clear() {
        let (publisher, receiver) = PreviewPublisher::channel();
        let root = std::path::PathBuf::from("/fixture");
        publisher.publish_with_limit(
            crate::daemon::Preview::Failed {
                generation: 7,
                base: crate::index::Revision(0),
                root: root.clone(),
                message: "original".into(),
            },
            0,
        );
        assert!(matches!(&receiver.borrow().get(&root).unwrap().preview,
            crate::daemon::Preview::Failed { message, .. } if message.contains("memory limit")));
        publisher.publish_with_limit(crate::daemon::Preview::Clear { generation: 7 }, 0);
        assert!(matches!(
            &receiver.borrow().get(&root).unwrap().preview,
            crate::daemon::Preview::Clear { generation: 7 }
        ));
    }

    #[tokio::test]
    async fn late_direct_feed_sends_completion_before_later_batches() {
        use crate::api::direct::live::DirectLiveEvent;
        use std::sync::Arc;
        let (events, receiver) = tokio::sync::broadcast::channel(4);
        let (terminal, terminal_receiver) = tokio::sync::watch::channel(None);
        terminal.send_replace(Some(Arc::new(DirectLiveEvent::Finished { sequence: 5 })));
        events
            .send(Arc::new(DirectLiveEvent::Batch {
                sequence: 6,
                entries: Vec::new(),
                directories: Vec::new(),
            }))
            .unwrap();
        let mut feed = DirectFeed::new(receiver, terminal_receiver);
        assert!(matches!(
            feed.next().await.unwrap().as_ref(),
            DirectLiveEvent::Finished { sequence: 5 }
        ));
        assert!(matches!(
            feed.next().await.unwrap().as_ref(),
            DirectLiveEvent::Batch { sequence: 6, .. }
        ));
    }

    #[tokio::test]
    async fn direct_feed_reports_lag_and_late_completion() {
        use crate::api::direct::live::DirectLiveEvent;
        use std::sync::Arc;
        let (events, receiver) = tokio::sync::broadcast::channel(2);
        let (terminal, terminal_receiver) = tokio::sync::watch::channel(None);
        let mut feed = DirectFeed::new(receiver, terminal_receiver);
        for sequence in 1..=3 {
            events
                .send(Arc::new(DirectLiveEvent::Batch {
                    sequence,
                    entries: Vec::new(),
                    directories: Vec::new(),
                }))
                .unwrap();
        }
        assert_eq!(
            feed.next().await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let late = events.subscribe();
        terminal.send_replace(Some(Arc::new(DirectLiveEvent::Finished { sequence: 3 })));
        let mut feed = DirectFeed::new(late, terminal.subscribe());
        assert!(matches!(
            feed.next().await.unwrap().as_ref(),
            DirectLiveEvent::Finished { sequence: 3 }
        ));
        terminal.send_replace(Some(Arc::new(DirectLiveEvent::Invalidated { sequence: 3 })));
        assert_eq!(
            feed.next().await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn shared_direct_cursor_splits_entries_before_directory_updates() {
        use crate::{
            api::{
                direct::live::DirectLiveEvent,
                direct::mft::{DirectoryProgress, LinkIdentity, ObservedLink},
            },
            snapshot::{ByteSizes, Bytes, Counts, EntryId, EntryKind},
        };
        use std::sync::Arc;
        let (events, receiver) = tokio::sync::broadcast::channel(8);
        let (terminal, terminal_receiver) = tokio::sync::watch::channel(None);
        let mut cursor = SharedDirectCursor::new(DirectFeed::new(receiver, terminal_receiver));
        let entry = |id| {
            ObservedLink {
                id,
                parent_id: 1,
                link: LinkIdentity {
                    parent: 1,
                    reference: id,
                    name: format!("f{id}").into(),
                },
                observation: crate::scan::Observation {
                    path: std::env::temp_dir().join(format!("f{id}")),
                    kind: EntryKind::File,
                    object: None,
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(1),
                        allocated: Bytes::Known(1),
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                },
            }
            .into_provisional_indexed()
        };
        events
            .send(Arc::new(DirectLiveEvent::Batch {
                sequence: 1,
                entries: (2..1026).map(entry).collect(),
                directories: vec![DirectoryProgress {
                    id: EntryId(1),
                    descendants: Counts {
                        files: 1024,
                        directories: 0,
                    },
                    subtree_bytes: ByteSizes {
                        apparent: Bytes::Partial(3),
                        allocated: Bytes::Partial(3),
                    },
                }],
            }))
            .unwrap();
        assert_eq!(cursor.scan(64).await.unwrap().unwrap().len(), 64);
        assert!(cursor.updates(4).unwrap().is_empty());
        for _ in 0..15 {
            assert_eq!(cursor.scan(64).await.unwrap().unwrap().len(), 64);
        }
        assert_eq!(cursor.updates(4).unwrap().len(), 1);
        terminal.send_replace(Some(Arc::new(DirectLiveEvent::Finished { sequence: 1 })));
        assert!(cursor.scan(2).await.unwrap().is_none());
        events
            .send(Arc::new(DirectLiveEvent::Batch {
                sequence: 2,
                entries: vec![entry(2)],
                directories: Vec::new(),
            }))
            .unwrap();
        let follow = cursor.scan(2).await.unwrap().unwrap();
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0].entry.id, EntryId(2));
        terminal.send_replace(Some(Arc::new(DirectLiveEvent::Invalidated { sequence: 2 })));
        assert_eq!(
            cursor.updates(4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn indexer_session_forwards_progress() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (_previews, receiver) = PreviewPublisher::channel();
        let (progress, progress_receiver) =
            tokio::sync::watch::channel(std::collections::BTreeMap::new());
        let item = super::super::Progress {
            root: "/fixture".into(),
            phase: super::super::RefreshPhase::Scanning,
            observed: 7,
            issues: 0,
            message: None,
            loading: Some(crate::loading::LoadingProgress {
                kind: crate::loading::LoadingKind::Files,
                completed: 2,
                total: Some(5),
            }),
        };
        let mut second = item.clone();
        second.root = "/fixture-two".into();
        second.observed = 11;
        progress.send_modify(|roots| {
            roots.insert(item.root.clone(), std::sync::Arc::new(item));
            roots.insert(second.root.clone(), std::sync::Arc::new(second));
        });
        // A late-joining server must receive the existing snapshot without a
        // further scan event or filesystem change.
        let (mut client, server) = tokio::io::duplex(4096);
        let worker = tokio::spawn(serve_indexer_with_progress(
            server,
            control,
            "e".repeat(32),
            receiver,
            Some(progress_receiver),
        ));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        let event = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(event.message, Response::Event { event } if matches!(&*event, StreamEvent::Progress { roots } if roots.len() == 2 && roots.iter().any(|root| root.observed == 7 && root.loading == Some(crate::loading::LoadingProgress { kind: crate::loading::LoadingKind::Files, completed: 2, total: Some(5) })) && roots.iter().any(|root| root.observed == 11)))
        );
        worker.abort();
    }

    #[tokio::test]
    async fn completed_root_fences_unseen_indexer_preview_before_progress() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (previews, receiver) = PreviewPublisher::channel();
        let root = std::path::PathBuf::from("/fixture");
        let failed = |generation| crate::daemon::Preview::Failed {
            generation,
            base: crate::index::Revision(1),
            root: root.clone(),
            message: "old".into(),
        };
        previews.publish(failed(1));
        previews.finish_root(&root);
        let closed = receiver.borrow().get(&root).cloned().unwrap();
        assert!(closed.terminal);
        assert!(matches!(
            &closed.preview,
            crate::daemon::Preview::Clear { generation: 1 }
        ));
        previews.publish(failed(1));
        assert_eq!(
            receiver.borrow().get(&root).unwrap().sequence,
            closed.sequence
        );
        let (progress, progress_receiver) = tokio::sync::watch::channel(BTreeMap::new());
        let status = super::super::Progress {
            root: root.clone(),
            phase: super::super::RefreshPhase::Complete,
            observed: 1,
            issues: 0,
            message: None,
            loading: None,
        };
        progress.send_modify(|roots| {
            roots.insert(root.clone(), std::sync::Arc::new(status));
        });
        let (mut client, server) = tokio::io::duplex(4096);
        let worker = tokio::spawn(serve_indexer_with_progress(
            server,
            control,
            "e".repeat(32),
            receiver,
            Some(progress_receiver),
        ));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_frame_async::<Response>(&mut client),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(event.message, Response::Event { event } if matches!(*event, StreamEvent::Progress { .. }))
        );
        previews.publish(failed(2));
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_frame_async::<Response>(&mut client),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(event.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 2, problem: Some(_), .. }))
        );
        worker.abort();
    }

    #[cfg(windows)]
    #[test]
    fn finishing_preview_resolves_equivalent_windows_root_spelling() {
        let temp = tempfile::tempdir().unwrap();
        let native = std::fs::canonicalize(temp.path()).unwrap();
        let indexed = dunce::simplified(&native).to_owned();
        assert_ne!(native, indexed);
        let (publisher, receiver) = PreviewPublisher::channel();
        publisher.publish(crate::daemon::Preview::Failed {
            generation: 1,
            base: crate::index::Revision(0),
            root: indexed.clone(),
            message: "old".into(),
        });
        publisher.finish_root(&native);
        publisher.publish(crate::daemon::Preview::Failed {
            generation: 1,
            base: crate::index::Revision(0),
            root: native.clone(),
            message: "late".into(),
        });
        let current = receiver.borrow();
        let frame = current.get(&indexed).unwrap();
        assert!(frame.terminal);
        assert!(matches!(
            &frame.preview,
            crate::daemon::Preview::Clear { generation: 1 }
        ));
        assert_eq!(current.len(), 1);
    }

    #[tokio::test]
    async fn indexer_session_clears_interleaved_generations_independently() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (previews, receiver) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(1024);
        let worker = tokio::spawn(serve_indexer(server, control, "c".repeat(32), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        for generation in [1, 2] {
            previews.publish(crate::daemon::Preview::Failed {
                generation,
                base: crate::index::Revision(generation),
                root: format!("/root-{generation}").into(),
                message: "failed".into(),
            });
            let event = read_frame_async::<Response>(&mut client).await.unwrap();
            assert!(matches!(event.message, Response::Event { .. }));
        }
        previews.publish(crate::daemon::Preview::Clear { generation: 1 });
        let event = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(event.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 1, base: crate::index::Revision(1), snapshot: None, problem: None, .. }))
        );
        drop(previews);
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn coalesced_preview_clear_invalidates_prior_generation() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (previews, receiver) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(4096);
        let worker = tokio::spawn(serve_indexer(server, control, "d".repeat(32), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        previews.publish(crate::daemon::Preview::Failed {
            generation: 1,
            base: crate::index::Revision(1),
            root: "/first".into(),
            message: "first".into(),
        });
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        previews.publish(crate::daemon::Preview::Clear { generation: 1 });
        previews.publish(crate::daemon::Preview::Failed {
            generation: 2,
            base: crate::index::Revision(2),
            root: "/second".into(),
            message: "second".into(),
        });
        let reset = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(reset.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 1, snapshot: None, problem: None, .. }))
        );
        let next = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(next.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 2, problem: Some(_), .. }))
        );
        drop(previews);
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn coalesced_replacement_clears_previous_generation_on_same_root() {
        let control = std::sync::Arc::new(FakeIndexer(std::sync::Mutex::new(None)));
        let (previews, receiver) = PreviewPublisher::channel();
        let (mut client, server) = tokio::io::duplex(4096);
        let worker = tokio::spawn(serve_indexer(server, control, "d".repeat(32), receiver));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        let failed = |generation| crate::daemon::Preview::Failed {
            generation,
            base: crate::index::Revision(generation),
            root: "/root".into(),
            message: "failed".into(),
        };
        previews.publish(failed(1));
        let _ = read_frame_async::<Response>(&mut client).await.unwrap();
        previews.publish(crate::daemon::Preview::Clear { generation: 1 });
        previews.publish(failed(2));
        let reset = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(reset.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 1, snapshot: None, problem: None, .. }))
        );
        let next = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(
            matches!(next.message, Response::Event { event } if matches!(*event, StreamEvent::Preview { generation: 2, problem: Some(_), .. }))
        );
        drop(previews);
        worker.await.unwrap().unwrap();
    }

    #[test]
    fn connection_replacement_invalidates_requests_and_old_generations() {
        let mut fence = SessionFence::default();
        let first = "1".repeat(32);
        let second = "2".repeat(32);
        assert!(fence.begin(1).is_err());
        assert!(fence.attach(first.clone()).unwrap().is_empty());
        fence.begin(1).unwrap();
        fence.admit(1, 9).unwrap();
        assert!(fence.accepts(&first, 9));
        assert!(fence.admit(1, 10).is_err());
        assert!(fence.accepts(&first, 9));
        assert!(fence.attach("invalid".into()).is_err());
        assert!(fence.accepts(&first, 9));
        assert!(!fence.finish(1, &second, 9));
        assert_eq!(fence.attach(second.clone()).unwrap(), vec![1]);
        assert!(!fence.accepts(&first, 9));
        fence.begin(2).unwrap();
        fence.admit(2, 9).unwrap();
        assert!(!fence.finish(2, &first, 9));
        assert!(fence.finish(2, &second, 9));
        assert!(!fence.finish(2, &second, 9));
    }

    #[test]
    fn pending_requests_are_bounded_and_rejections_release_capacity() {
        let mut fence = SessionFence::default();
        fence.attach("a".repeat(32)).unwrap();
        for id in 0..MAX_PENDING as u64 {
            fence.begin(id).unwrap();
        }
        assert_eq!(
            fence.begin(100).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(fence.reject(0));
        assert!(!fence.reject(0));
        fence.begin(100).unwrap();
        fence.admit(100, 7).unwrap();
        assert!(!fence.reject(100));
        assert!(fence.accepts(&"a".repeat(32), 7));
    }

    #[test]
    fn round_trip_and_reject_invalid_frames() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 42, Request::Roots).unwrap();
        let frame = read_frame::<Request>(&mut bytes.as_slice()).unwrap();
        assert_eq!(frame.id, 42);
        assert!(matches!(frame.message, Request::Roots));
        assert!(read_frame::<Request>(&mut [0xff; 4].as_slice()).is_err());
        assert!(read_frame::<Request>(&mut [0, 0, 0, 0].as_slice()).is_err());
        assert!(read_frame::<Request>(&mut [0, 0, 0, 2, b'{'].as_slice()).is_err());
        let invalid_version = br#"{"version":3,"id":1,"message":{"op":"roots"}}"#;
        let mut bad_frame = (invalid_version.len() as u32).to_be_bytes().to_vec();
        bad_frame.extend_from_slice(invalid_version);
        assert!(read_frame::<Request>(&mut bad_frame.as_slice()).is_err());
        let old_version = br#"{"version":1,"id":1,"message":{"op":"roots"}}"#;
        let mut old_frame = (old_version.len() as u32).to_be_bytes().to_vec();
        old_frame.extend_from_slice(old_version);
        assert!(read_frame::<Request>(&mut old_frame.as_slice()).is_err());
    }

    #[test]
    fn oversized_messages_never_write_a_partial_frame() {
        let mut output = Vec::new();
        let large = "x".repeat(MAX_FRAME_BYTES);
        assert!(write_frame(&mut output, 1, large).is_err());
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn async_frames_survive_fragmentation_and_preserve_order() {
        let (mut sender, mut receiver) = tokio::io::duplex(8);
        let writer = tokio::spawn(async move {
            write_frame_async(&mut sender, 1, Request::Roots)
                .await
                .unwrap();
            write_frame_async(&mut sender, 2, Request::Roots)
                .await
                .unwrap();
        });
        assert_eq!(
            read_frame_async::<Request>(&mut receiver).await.unwrap().id,
            1
        );
        assert_eq!(
            read_frame_async::<Request>(&mut receiver).await.unwrap().id,
            2
        );
        writer.await.unwrap();
    }
}
