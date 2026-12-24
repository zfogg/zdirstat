//! Server-side request proxy for one authenticated indexer connection.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, mpsc},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc as async_mpsc,
};

use super::{
    DirectOperation, DirectResult, Envelope, MAX_PENDING, Request, Response, SessionFence,
    read_frame_async, write_frame_async,
};
use crate::api::{ReconcileCompletion, Refresh, RefreshReply, RootRequest, StreamEvent};

enum Command {
    PreviewPage {
        request: crate::api::PreviewDirectoryRequest,
        reply: mpsc::SyncSender<Result<crate::api::PreviewDirectoryPage, String>>,
    },
    Refresh {
        root: PathBuf,
        reply: mpsc::SyncSender<RefreshReply>,
    },
    Force {
        root: PathBuf,
        reply: mpsc::SyncSender<Option<u64>>,
        completion: ReconcileCompletion,
    },
    Reconcile {
        root: PathBuf,
        path: Option<PathBuf>,
        reply: mpsc::SyncSender<bool>,
        completion: ReconcileCompletion,
    },
    ClaimScan {
        root: PathBuf,
        instance: String,
        recovery: bool,
        session: (String, u64),
        reply: tokio::sync::oneshot::Sender<io::Result<super::ScanToken>>,
    },
}

enum Pending {
    PreviewPage {
        reply: mpsc::SyncSender<Result<crate::api::PreviewDirectoryPage, String>>,
        request: crate::api::PreviewDirectoryRequest,
    },
    Refresh(mpsc::SyncSender<RefreshReply>),
    Force {
        reply: Option<mpsc::SyncSender<Option<u64>>>,
        completion: ReconcileCompletion,
    },
    Reconcile {
        reply: Option<mpsc::SyncSender<bool>>,
        completion: ReconcileCompletion,
    },
    ClaimScan(tokio::sync::oneshot::Sender<io::Result<super::ScanToken>>),
}

/// Synchronous admission interface. Its actor must run on a different thread
/// from the API runtime, because callers wait briefly for the admission reply.
pub struct Proxy {
    roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    commands: async_mpsc::Sender<Command>,
    session: Arc<RwLock<Option<(String, u64)>>>,
    requires_session: bool,
    direct_slots: Arc<tokio::sync::Semaphore>,
}

impl Proxy {
    fn request_reconciliation(
        &self,
        root: &Path,
        path: Option<&Path>,
        completion: ReconcileCompletion,
    ) -> bool {
        if !(self.roots)().iter().any(|configured| configured == root)
            || path.is_some_and(|path| !crate::api::mutation_path_in_scope(root, path))
        {
            return false;
        }
        let (reply, received) = mpsc::sync_channel(1);
        if self
            .commands
            .try_send(Command::Reconcile {
                root: root.to_owned(),
                path: path.map(Path::to_owned),
                reply,
                completion,
            })
            .is_err()
        {
            return false;
        }
        received
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false)
    }
    /// Request replacement of a direct source owned by this session. The
    /// returned generation is valid only while the primary session remains.
    pub async fn restart_direct(
        &self,
        database: &Path,
        root: &Path,
        source_instance: &str,
        lease: &super::ScanToken,
    ) -> io::Result<String> {
        self.restart_direct_for(database, root, source_instance, lease, None)
            .await
    }

    async fn restart_direct_for(
        &self,
        database: &Path,
        root: &Path,
        source_instance: &str,
        lease: &super::ScanToken,
        owner: Option<&(String, u64)>,
    ) -> io::Result<String> {
        if !(self.roots)().iter().any(|configured| configured == root)
            || source_instance.len() != 32
            || !source_instance.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !lease.valid()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "direct restart unavailable",
            ));
        }
        let session = self
            .session
            .read()
            .map_err(|_| io::Error::other("bridge session lock unavailable"))?
            .clone()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "indexer bridge disconnected")
            })?;
        if owner.is_some_and(|owner| owner != &session) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct restart owner changed",
            ));
        }
        let _slot = self
            .direct_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "direct bridge is busy"))?;
        let mut stream =
            tokio::time::timeout(Duration::from_secs(5), super::endpoint::connect(database))
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "direct bridge connect timed out")
                })??;
        let hello = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_async::<Response>(&mut stream),
        )
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "direct bridge handshake timed out")
        })??;
        if hello.id != 0
            || !matches!(hello.message, Response::Hello { instance, .. } if instance == session.0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct bridge instance changed",
            ));
        }
        if self
            .session
            .read()
            .map_err(|_| io::Error::other("bridge session lock unavailable"))?
            .as_ref()
            != Some(&session)
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct restart owner disconnected",
            ));
        }
        write_frame_async(
            &mut stream,
            1,
            Request::RestartDirect {
                root: RootRequest {
                    root: root.to_owned(),
                },
                instance: source_instance.to_owned(),
                lease: Some(lease.clone()),
            },
        )
        .await?;
        let mut events = 0usize;
        let replacement = loop {
            let reply = tokio::select! {
                reply = read_frame_async::<Response>(&mut stream) => reply?,
                _ = async {
                    loop {
                        if self.session.read().ok().and_then(|current| current.clone()).as_ref() != Some(&session) { break; }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                } => return Err(io::Error::new(io::ErrorKind::BrokenPipe, "direct restart owner disconnected")),
            };
            match reply.message {
                Response::Event { .. } if reply.id == 0 && events < 64 => events += 1,
                Response::DirectRestart {
                    instance: Some(instance),
                    error: None,
                } if reply.id == 1 => break instance,
                Response::DirectRestart {
                    instance: None,
                    error: Some(_),
                } if reply.id == 1 => {
                    return Err(io::Error::other(
                        "direct restart rejected or source changed",
                    ));
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid direct restart response",
                    ));
                }
            }
        };
        if replacement == source_instance
            || replacement.len() != 32
            || !replacement.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self
                .session
                .read()
                .map_err(|_| io::Error::other("bridge session lock unavailable"))?
                .as_ref()
                != Some(&session)
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct restart generation or session changed",
            ));
        }
        Ok(replacement)
    }

    async fn claim_scan_inner(
        &self,
        root: &Path,
        instance: &str,
        recovery: bool,
    ) -> io::Result<super::ScanToken> {
        self.claim_scan_for(root, instance, recovery, None).await
    }

    async fn claim_scan_for(
        &self,
        root: &Path,
        instance: &str,
        recovery: bool,
        owner: Option<&(String, u64)>,
    ) -> io::Result<super::ScanToken> {
        if !(self.roots)().iter().any(|configured| configured == root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "direct scan root unavailable",
            ));
        }
        let session = self
            .session
            .read()
            .map_err(|_| io::Error::other("bridge session lock unavailable"))?
            .clone()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "indexer bridge disconnected")
            })?;
        if owner.is_some_and(|owner| owner != &session) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct scan owner changed",
            ));
        }
        let (reply, received) = tokio::sync::oneshot::channel();
        self.commands
            .try_send(Command::ClaimScan {
                root: root.to_owned(),
                instance: instance.to_owned(),
                recovery,
                session: session.clone(),
                reply,
            })
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "bridge command queue full"))?;
        let token = tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "direct scan claim timed out"))?
            .map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "indexer bridge disconnected")
            })??;
        if !token.valid()
            || self
                .session
                .read()
                .map_err(|_| io::Error::other("bridge session lock unavailable"))?
                .as_ref()
                != Some(&session)
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct scan claim became stale",
            ));
        }
        Ok(token)
    }

    /// Discover the indexer's current direct-source generations. The result
    /// is invalid as soon as the primary bridge connection changes.
    pub async fn direct_roots(
        &self,
        database: &Path,
    ) -> io::Result<Vec<super::DirectAnnouncement>> {
        let session = self
            .session
            .read()
            .map_err(|_| io::Error::other("bridge session lock unavailable"))?
            .clone()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "indexer bridge disconnected")
            })?;
        let _slot = self
            .direct_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "direct bridge is busy"))?;
        let operation = async {
            let mut stream = super::endpoint::connect(database).await?;
            let hello = read_frame_async::<Response>(&mut stream).await?;
            let Response::Hello { instance, .. } = hello.message else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid direct bridge handshake",
                ));
            };
            if hello.id != 0 || instance != session.0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct bridge instance changed",
                ));
            }
            write_frame_async(&mut stream, 1, Request::DirectRoots).await?;
            let mut events = 0usize;
            let roots = loop {
                let reply = read_frame_async::<Response>(&mut stream).await?;
                match reply.message {
                    Response::Event { .. } if reply.id == 0 && events < 64 => events += 1,
                    Response::DirectRoots { roots } if reply.id == 1 => break roots,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid direct root response",
                        ));
                    }
                }
            };
            let configured = (self.roots)();
            let mut seen = std::collections::BTreeSet::new();
            if roots.len() > crate::api::direct_mft::MAX_DIRECT_ROOTS
                || roots.iter().any(|root| {
                    !configured.contains(&root.root)
                        || !seen.insert(&root.root)
                        || root.instance.len() != 32
                        || !root.instance.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid direct root advertisement",
                ));
            }
            if self
                .session
                .read()
                .map_err(|_| io::Error::other("bridge session lock unavailable"))?
                .as_ref()
                != Some(&session)
            {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "indexer bridge connection changed",
                ));
            }
            Ok(roots)
        };
        tokio::time::timeout(Duration::from_secs(5), operation)
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "direct root discovery timed out")
            })?
    }

    /// Issue one direct-source operation over its own authenticated local
    /// connection. Dropping the future closes that connection and cancels
    /// the indexer's in-flight request without disrupting other clients.
    pub async fn direct(
        &self,
        database: &Path,
        root: &Path,
        source_instance: &str,
        operation: DirectOperation,
    ) -> io::Result<DirectResult> {
        self.direct_with_lease(database, root, source_instance, operation, None)
            .await
    }

    async fn direct_with_lease(
        &self,
        database: &Path,
        root: &Path,
        source_instance: &str,
        operation: DirectOperation,
        lease: Option<super::ScanToken>,
    ) -> io::Result<DirectResult> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || !(self.roots)().iter().any(|configured| configured == root)
            || source_instance.len() != 32
            || !source_instance.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "direct source is outside the connected indexer scope",
            ));
        }
        let expected = DirectExpectation::new(&operation)?;
        let session = self
            .session
            .read()
            .map_err(|_| io::Error::other("bridge session lock unavailable"))?
            .clone()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "indexer bridge disconnected")
            })?;
        let _slot = self
            .direct_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "direct bridge is busy"))?;
        let operation = async {
            let mut stream = super::endpoint::connect(database).await?;
            let hello = read_frame_async::<Response>(&mut stream).await?;
            let Response::Hello {
                instance, roots, ..
            } = hello.message
            else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid direct bridge handshake",
                ));
            };
            if hello.id != 0
                || instance != session.0
                || roots
                    .as_ref()
                    .is_some_and(|roots| !roots.iter().any(|item| item.root == root))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct bridge instance or scope changed",
                ));
            }
            write_frame_async(
                &mut stream,
                1,
                Request::Direct {
                    root: RootRequest {
                        root: root.to_owned(),
                    },
                    instance: source_instance.to_owned(),
                    operation,
                    lease,
                },
            )
            .await?;
            let mut events = 0usize;
            let result = loop {
                let reply = read_frame_async::<Response>(&mut stream).await?;
                match reply.message {
                    Response::Event { .. } if reply.id == 0 && events < 64 => events += 1,
                    Response::Direct {
                        result: Some(result),
                        error: None,
                    } if reply.id == 1 => break Ok(result),
                    Response::Direct {
                        result: None,
                        error: Some(error),
                    } if reply.id == 1 => {
                        break Err(if error == super::DIRECT_BUSY_RESPONSE {
                            io::Error::new(io::ErrorKind::WouldBlock, "direct indexer is busy")
                        } else {
                            io::Error::other("direct indexer request failed or source changed")
                        });
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid direct bridge response",
                        ));
                    }
                }
            };
            if self
                .session
                .read()
                .map_err(|_| io::Error::other("bridge session lock unavailable"))?
                .as_ref()
                != Some(&session)
            {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "indexer bridge connection changed",
                ));
            }
            let result = result?;
            expected.validate(root, &result)?;
            Ok(result)
        };
        tokio::time::timeout(Duration::from_secs(30), operation)
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "direct indexer request timed out")
            })?
    }
}

enum DirectExpectation {
    Verify,
    Page {
        directory: u64,
        cursor: Option<String>,
        limit: usize,
    },
    Scan {
        limit: usize,
    },
    Updates {
        limit: usize,
    },
    Lookup,
}

struct RemoteDirectQuery {
    proxy: Arc<Proxy>,
    database: PathBuf,
    root: PathBuf,
    instance: String,
    runtime: &'static tokio::runtime::Runtime,
    lease: super::ScanToken,
}

impl RemoteDirectQuery {
    fn call(
        &self,
        operation: DirectOperation,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<DirectResult> {
        self.runtime.block_on(async {
            tokio::select! {
                result = self.proxy.direct_with_lease(&self.database, &self.root, &self.instance, operation, Some(self.lease.clone())) => result,
                _ = async { while !cancelled() { tokio::time::sleep(Duration::from_millis(25)).await; } } =>
                    Err(io::Error::from(io::ErrorKind::Interrupted)),
            }
        })
    }
}

impl crate::api::direct_mft::DirectQuery for RemoteDirectQuery {
    fn verify(&self) -> io::Result<()> {
        match self.call(DirectOperation::Verify, || false)? {
            DirectResult::Verified => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected direct bridge verification",
            )),
        }
    }
    fn page(
        &mut self,
        directory: u64,
        cursor: Option<&str>,
        max_work: usize,
        limit: usize,
        cancelled: &mut dyn FnMut() -> std::ops::ControlFlow<()>,
    ) -> io::Result<crate::api::direct_mft::QueryPage> {
        match self.call(
            DirectOperation::Page {
                directory,
                cursor: cursor.map(str::to_owned),
                max_work,
                limit,
            },
            || cancelled().is_break(),
        )? {
            DirectResult::Page { page } => Ok(page),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected direct bridge page",
            )),
        }
    }
    fn scan_next(
        &mut self,
        max_work: usize,
        limit: usize,
        cancelled: &mut dyn FnMut() -> std::ops::ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        match self.call(DirectOperation::Scan { max_work, limit }, || {
            cancelled().is_break()
        })? {
            DirectResult::Scan { entries } => Ok(entries),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected direct bridge scan",
            )),
        }
    }
    fn follow_next(
        &mut self,
        limit: usize,
        cancelled: &mut dyn FnMut() -> std::ops::ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        match self.call(DirectOperation::Follow { limit }, || cancelled().is_break())? {
            DirectResult::Scan { entries } => Ok(entries),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected direct bridge follow",
            )),
        }
    }
    fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation> {
        match self.call(DirectOperation::Lookup { id }, || false)? {
            DirectResult::Lookup { observation } => Ok(observation.into()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected direct bridge lookup",
            )),
        }
    }
    fn take_directory_updates(
        &mut self,
        limit: usize,
    ) -> io::Result<Vec<crate::api::direct_mft::DirectoryProgress>> {
        match self.call(DirectOperation::Updates { limit }, || false)? {
            DirectResult::Updates { directories } => Ok(directories),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected direct bridge updates",
            )),
        }
    }
}

/// Create a local worker adapter for a verified remote direct source. All
/// operations remain tied to the current primary bridge connection.
pub async fn spawn_remote_direct_worker(
    proxy: Arc<Proxy>,
    database: PathBuf,
    root: PathBuf,
    instance: String,
) -> io::Result<crate::api::direct_supervisor::DirectWorker> {
    let (sender, worker, _) =
        spawn_remote_with_lease(proxy, database, root, instance, None).await?;
    Ok((sender, worker))
}

async fn spawn_remote_with_lease(
    proxy: Arc<Proxy>,
    database: PathBuf,
    root: PathBuf,
    instance: String,
    owner: Option<(String, u64)>,
) -> io::Result<(
    crate::api::direct_mft::DirectRequestSender,
    std::thread::JoinHandle<io::Result<()>>,
    super::ScanToken,
)> {
    use crate::api::direct_mft::DirectContinuity;
    let roots = proxy.direct_roots(&database).await?;
    let mut waiting = roots
        .iter()
        .find(|source| {
            source.root == root
                && source.instance == instance
                && source.startup.restart_admissible()
                && source.startup.continuity != DirectContinuity::Unknown
        })
        .map(|source| source.startup.waiting_for_changes)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "direct bridge source is not ready with continuity evidence",
            )
        })?;
    if !waiting {
        match proxy
            .direct(&database, &root, &instance, DirectOperation::Verify)
            .await
        {
            Ok(DirectResult::Verified) => {}
            result => {
                waiting = proxy.direct_roots(&database).await?.iter().any(|source| {
                    source.root == root
                        && source.instance == instance
                        && source.startup.waiting_for_changes
                        && source.startup.restart_admissible()
                        && source.startup.continuity != DirectContinuity::Unknown
                });
                if !waiting {
                    return Err(result.err().unwrap_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected direct bridge verification",
                        )
                    }));
                }
            }
        }
    }
    let lease = match proxy
        .claim_scan_for(&root, &instance, false, owner.as_ref())
        .await
    {
        Ok(lease) => lease,
        Err(_) if waiting => {
            proxy
                .claim_scan_for(&root, &instance, true, owner.as_ref())
                .await?
        }
        Err(error) => return Err(error),
    };
    let worker_lease = lease.clone();
    let runtime = remote_direct_runtime()?;
    let (sender, worker) = crate::api::direct_mft::spawn_direct_worker(8, move |requests| {
        let mut source = RemoteDirectQuery {
            proxy,
            database,
            root,
            instance,
            runtime,
            lease: worker_lease,
        };
        crate::api::direct_mft::serve_direct_requests(&mut source, requests);
        Ok(())
    })?;
    sender.mark_proxy_observed();
    if waiting {
        sender.mark_waiting_for_changes();
    }
    Ok((sender, worker, lease))
}

struct AttachedRemote {
    source: String,
    local: String,
    lease: super::ScanToken,
    worker: std::thread::JoinHandle<io::Result<()>>,
}

struct RemoteRestartRequest {
    root: PathBuf,
    expected: String,
    reply: tokio::sync::oneshot::Sender<io::Result<String>>,
}

struct RemoteRestarter {
    root: PathBuf,
    requests: async_mpsc::Sender<RemoteRestartRequest>,
}

impl crate::api::direct_supervisor::RestartSource for RemoteRestarter {
    fn try_restart(
        &self,
        expected: &str,
    ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        self.requests
            .try_send(RemoteRestartRequest {
                root: self.root.clone(),
                expected: expected.to_owned(),
                reply,
            })
            .map_err(|error| match error {
                async_mpsc::error::TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "direct restart queue full")
                }
                async_mpsc::error::TrySendError::Closed(_) => io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "direct restart supervisor stopped",
                ),
            })?;
        Ok(receiver)
    }
}

struct RemoteRegistrations {
    api: crate::api::Api,
    roots: BTreeMap<PathBuf, AttachedRemote>,
}

impl RemoteRegistrations {
    fn remove(&mut self, root: &Path) {
        if let Some(entry) = self.roots.remove(root) {
            let _ = self.api.detach_direct_instance(root, &entry.local);
            // Detaching signals shutdown. Do not block the async runtime while
            // a worker is finishing its final cancellable bridge request.
            drop(entry.worker);
        }
    }

    fn clear(&mut self) {
        let roots: Vec<_> = self.roots.keys().cloned().collect();
        for root in roots {
            self.remove(&root);
        }
    }
}

impl Drop for RemoteRegistrations {
    fn drop(&mut self) {
        self.clear();
    }
}

struct PreparedRemote {
    source: String,
    sender: crate::api::direct_mft::DirectRequestSender,
    worker: std::thread::JoinHandle<io::Result<()>>,
    lease: super::ScanToken,
}

async fn prepare_remote_restart(
    proxy: Arc<Proxy>,
    database: PathBuf,
    root: PathBuf,
    remote: String,
    lease: super::ScanToken,
    owner: (String, u64),
) -> io::Result<PreparedRemote> {
    let source = proxy
        .restart_direct_for(&database, &root, &remote, &lease, Some(&owner))
        .await?;
    let (sender, worker, lease) =
        spawn_remote_with_lease(proxy, database, root, source.clone(), Some(owner)).await?;
    Ok(PreparedRemote {
        source,
        sender,
        worker,
        lease,
    })
}

/// Keep the read-only server's direct registry aligned with the authenticated
/// indexer session. A lost session removes its registrations; a transient
/// discovery failure alone does not replace a still-live scan generation.
pub async fn supervise_remote_direct(proxy: Arc<Proxy>, database: PathBuf, api: crate::api::Api) {
    use crate::api::direct_mft::DirectContinuity;
    use futures_util::{StreamExt, stream::FuturesUnordered};
    let mut registrations = RemoteRegistrations {
        api,
        roots: BTreeMap::new(),
    };
    let mut previous_session = None;
    let mut recoveries = BTreeMap::<PathBuf, (String, super::ScanToken)>::new();
    let (restart_sender, mut restarts) = async_mpsc::channel::<RemoteRestartRequest>(32);
    let mut pending = FuturesUnordered::new();
    let mut restarting = std::collections::BTreeSet::new();
    let mut recovery_tasks = FuturesUnordered::new();
    let mut recovering = BTreeMap::<PathBuf, (String, Arc<std::sync::atomic::AtomicBool>)>::new();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            Some(request) = restarts.recv() => {
                let source = registrations.roots.get(&request.root)
                    .filter(|entry| entry.local == request.expected)
                    .map(|entry| (entry.source.clone(), entry.lease.clone()));
                let Some((source, lease)) = source else {
                    let _ = request.reply.send(Err(io::Error::new(io::ErrorKind::NotFound, "direct source changed")));
                    continue;
                };
                if restarting.len() >= 32 || !restarting.insert(request.root.clone()) {
                    let _ = request.reply.send(Err(io::Error::new(io::ErrorKind::WouldBlock, "direct restart already pending")));
                    continue;
                }
                let proxy = proxy.clone();
                let database = database.clone();
                let Some(owner) = proxy.session.read().ok().and_then(|session| session.clone()) else {
                    restarting.remove(&request.root);
                    let _ = request.reply.send(Err(io::Error::new(io::ErrorKind::NotConnected, "indexer bridge disconnected")));
                    continue;
                };
                pending.push(async move {
                    let result = prepare_remote_restart(proxy, database, request.root.clone(), source, lease, owner).await;
                    (request, result)
                });
                continue;
            }
            Some((request, result)) = pending.next(), if !pending.is_empty() => {
                restarting.remove(&request.root);
                let still_owned = registrations.roots.get(&request.root).is_some_and(|entry| entry.local == request.expected);
                let result = match result {
                    Ok(prepared) if still_owned => match registrations.api.replace_direct(&request.root, &request.expected, prepared.sender.clone()) {
                        Ok(local) => {
                            let old = registrations.roots.insert(request.root.clone(), AttachedRemote {
                                source: prepared.source, local: local.clone(), lease: prepared.lease, worker: prepared.worker,
                            });
                            drop(old);
                            Ok(local)
                        }
                        Err(error) => { prepared.sender.shutdown(); drop(prepared.worker); Err(error) }
                    },
                    Ok(prepared) => { prepared.sender.shutdown(); drop(prepared.worker); Err(io::Error::new(io::ErrorKind::NotFound, "direct source changed")) }
                    Err(error) => Err(error),
                };
                if result.is_err() && still_owned { registrations.remove(&request.root); }
                let _ = request.reply.send(result);
                continue;
            }
            Some((root, instance, owner, result)) = recovery_tasks.next(), if !recovery_tasks.is_empty() => {
                let result: io::Result<String> = result;
                recovering.remove(&root);
                let current = proxy.session.read().ok().and_then(|value| value.clone());
                if result.is_ok() && current == owner
                    && recoveries.get(&root).is_some_and(|(generation, _)| *generation == instance)
                {
                    recoveries.remove(&root);
                }
                continue;
            }
        }
        let session = proxy
            .session
            .read()
            .ok()
            .and_then(|session| session.clone());
        if session != previous_session {
            for (_, cancelled) in recovering.values() {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
            }
            pending.clear();
            restarting.clear();
            recovery_tasks.clear();
            recovering.clear();
            registrations.clear();
            recoveries.clear();
            previous_session = session.clone();
        }
        if session.is_none() {
            continue;
        }
        let Ok(sources) = proxy.direct_roots(&database).await else {
            continue;
        };
        recoveries.retain(|root, (instance, _)| {
            sources
                .iter()
                .any(|source| source.root == *root && source.instance == *instance)
        });
        for (root, (instance, cancelled)) in &recovering {
            if !sources
                .iter()
                .any(|source| source.root == *root && source.instance == *instance)
            {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let stale: Vec<_> = registrations
            .roots
            .iter()
            .filter_map(|(root, entry)| {
                if restarting.contains(root) {
                    return None;
                }
                let still_ready = sources.iter().any(|source| {
                    source.root == *root
                        && source.instance == entry.source
                        && source.startup.restart_admissible()
                        && source.startup.continuity != DirectContinuity::Unknown
                });
                (!still_ready || entry.worker.is_finished()).then(|| root.clone())
            })
            .collect();
        for root in stale {
            registrations.remove(&root);
        }
        for source in &sources {
            if source.startup.waiting_for_changes
                && source.startup.restart_admissible()
                && let Some(entry) = registrations.roots.get(&source.root)
                && entry.source == source.instance
                && let Some(local) = registrations.api.bridge_direct_source(&source.root)
                && local.instance == entry.local
            {
                local.sender.mark_waiting_for_changes();
            }
        }
        for source in sources {
            if !source.startup.restart_admissible()
                || source.startup.continuity == DirectContinuity::Unknown
                || recovering.contains_key(&source.root)
                || registrations.roots.contains_key(&source.root)
                || registrations
                    .api
                    .bridge_direct_source(&source.root)
                    .is_some()
            {
                continue;
            }
            let worker = spawn_remote_with_lease(
                proxy.clone(),
                database.clone(),
                source.root.clone(),
                source.instance.clone(),
                session.clone(),
            )
            .await;
            let (sender, worker, lease) = match worker {
                Ok(worker) => worker,
                // An abandoned cursor may only be reclaimed for an explicit
                // restart while the source is waiting. Do not automatically
                // restart it merely because a server reconnected.
                Err(_) if source.startup.waiting_for_changes => continue,
                Err(_) => {
                    let recovery = match recoveries.get(&source.root) {
                        Some((instance, token)) if instance == &source.instance => {
                            Some(token.clone())
                        }
                        _ => match proxy
                            .claim_scan_inner(&source.root, &source.instance, true)
                            .await
                        {
                            Ok(token) => {
                                recoveries.insert(
                                    source.root.clone(),
                                    (source.instance.clone(), token.clone()),
                                );
                                Some(token)
                            }
                            Err(_) => None,
                        },
                    };
                    if let Some(token) = recovery
                        && recovering.len() < 32
                    {
                        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        recovering.insert(
                            source.root.clone(),
                            (source.instance.clone(), cancelled.clone()),
                        );
                        let proxy = proxy.clone();
                        let database = database.clone();
                        let owner = session.clone();
                        recovery_tasks.push(async move {
                            let result = tokio::select! {
                                result = proxy.restart_direct_for(&database, &source.root, &source.instance, &token, owner.as_ref()) => result,
                                _ = async {
                                    while !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                    }
                                } => Err(io::Error::new(io::ErrorKind::Interrupted, "direct recovery generation changed")),
                            };
                            (source.root, source.instance, owner, result)
                        });
                    }
                    continue;
                }
            };
            // Discovery and claim are asynchronous; do not publish a worker
            // whose owning primary session was replaced in the meantime.
            if proxy.session.read().ok().and_then(|value| value.clone()) != session {
                sender.shutdown();
                drop(worker);
                break;
            }
            match registrations
                .api
                .attach_direct(source.root.clone(), sender.clone())
            {
                Ok(local) => {
                    let restarter = Arc::new(RemoteRestarter {
                        root: source.root.clone(),
                        requests: restart_sender.clone(),
                    });
                    if registrations
                        .api
                        .bind_direct_restarter(&source.root, &local, restarter)
                        .is_err()
                    {
                        let _ = registrations
                            .api
                            .detach_direct_instance(&source.root, &local);
                        drop(worker);
                        continue;
                    }
                    registrations.roots.insert(
                        source.root,
                        AttachedRemote {
                            source: source.instance,
                            local,
                            lease,
                            worker,
                        },
                    );
                }
                Err(_) => {
                    sender.shutdown();
                    drop(worker);
                }
            }
        }
    }
}

fn remote_direct_runtime() -> io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("zdirstat-bridge-io")
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| io::Error::other(error.clone()))
}

impl DirectExpectation {
    fn new(operation: &DirectOperation) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct bridge operation",
            )
        };
        Ok(match operation {
            DirectOperation::Verify => Self::Verify,
            DirectOperation::Page {
                directory,
                cursor,
                max_work,
                limit,
            } if *directory != 0
                && (1..=65_536).contains(max_work)
                && (1..=1024).contains(limit)
                && cursor.as_ref().is_none_or(|value| {
                    value.len() == 48 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                }) =>
            {
                Self::Page {
                    directory: *directory,
                    cursor: cursor.clone(),
                    limit: *limit,
                }
            }
            DirectOperation::Scan { max_work, limit }
                if (1..=65_536).contains(max_work) && (1..=1024).contains(limit) =>
            {
                Self::Scan { limit: *limit }
            }
            DirectOperation::Follow { limit } if (1..=1024).contains(limit) => {
                Self::Scan { limit: *limit }
            }
            DirectOperation::Updates { limit } if (1..=1024).contains(limit) => {
                Self::Updates { limit: *limit }
            }
            DirectOperation::Lookup { id } if *id != 0 => Self::Lookup,
            _ => return Err(invalid()),
        })
    }

    fn validate(&self, root: &Path, result: &DirectResult) -> io::Result<()> {
        use crate::snapshot::{Bytes, Coverage, EntryId};
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid direct bridge result");
        match (self, result) {
            (Self::Verify, DirectResult::Verified) => Ok(()),
            (
                Self::Page {
                    directory,
                    cursor,
                    limit,
                },
                DirectResult::Page { page },
            ) => {
                if page.entries.len() > *limit
                    || page.next.as_ref().is_some_and(|next| {
                        next.len() != 48
                            || !next.bytes().all(|byte| byte.is_ascii_hexdigit())
                            || cursor.as_ref() == Some(next)
                    })
                {
                    return Err(invalid());
                }
                super::super::client::validate_direct_entries(
                    root,
                    EntryId(*directory),
                    &page.entries,
                )
                .map_err(|_| invalid())
            }
            (Self::Scan { limit }, DirectResult::Scan { entries }) => {
                let entries = entries.as_deref().unwrap_or(&[]);
                if entries.len() > *limit {
                    return Err(invalid());
                }
                let mut ids = std::collections::HashSet::new();
                let mut paths = std::collections::HashSet::new();
                if entries.iter().any(|indexed| {
                    let entry = &indexed.entry;
                    entry.id.0 == 0
                        || entry
                            .parent
                            .is_none_or(|parent| parent.0 == 0 || parent == entry.id)
                        || !entry.path.is_absolute()
                        || !entry.path.starts_with(root)
                        || entry.path == root
                        || entry
                            .path
                            .components()
                            .any(|part| matches!(part, std::path::Component::ParentDir))
                        || entry.stale
                        || entry.coverage == Coverage::Complete
                        || indexed.direct_coverage == Coverage::Complete
                        || matches!(entry.subtree_bytes.apparent, Bytes::Known(_))
                        || matches!(entry.subtree_bytes.allocated, Bytes::Known(_))
                        || !ids.insert(entry.id)
                        || !paths.insert(&entry.path)
                }) {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            (Self::Updates { limit }, DirectResult::Updates { directories }) => {
                let mut ids = std::collections::HashSet::new();
                if directories.len() > *limit
                    || directories.iter().any(|directory| {
                        directory.id.0 == 0
                            || !ids.insert(directory.id)
                            || matches!(directory.subtree_bytes.apparent, Bytes::Known(_))
                            || matches!(directory.subtree_bytes.allocated, Bytes::Known(_))
                    })
                {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            (Self::Lookup, DirectResult::Lookup { observation }) => {
                if !observation.path.is_absolute()
                    || !observation.path.starts_with(root)
                    || observation
                        .path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                {
                    Err(invalid())
                } else {
                    Ok(())
                }
            }
            _ => Err(invalid()),
        }
    }
}

impl Refresh for Proxy {
    fn roots_if_available(&self) -> Option<Vec<PathBuf>> {
        // Pair the session and root snapshot with RootGuard's disconnect lock.
        let session = self.session.read().ok()?;
        let roots = (self.roots)();
        if session.is_none() && (self.requires_session || roots.is_empty()) {
            None
        } else {
            Some(roots)
        }
    }
    fn reconcile(&self, root: &Path, completion: ReconcileCompletion) -> bool {
        self.request_reconciliation(root, None, completion)
    }
    fn reconcile_path(&self, root: &Path, path: &Path, completion: ReconcileCompletion) -> bool {
        self.request_reconciliation(root, Some(path), completion)
    }
    fn preview_page(
        &self,
        request: crate::api::PreviewDirectoryRequest,
    ) -> Result<crate::api::PreviewDirectoryPage, String> {
        if !(self.roots)().contains(&request.root)
            || !(1..=crate::api::MAX_QUERY_PAGE).contains(&request.limit)
            || (request.after.is_some() && request.before.is_some())
        {
            return Err("preview root unavailable".into());
        }
        let (reply, received) = mpsc::sync_channel(1);
        self.commands
            .try_send(Command::PreviewPage { request, reply })
            .map_err(|_| "preview bridge busy".to_owned())?;
        received
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| Err("preview bridge timed out".into()))
    }
    fn roots(&self) -> Vec<PathBuf> {
        (self.roots)()
    }

    fn request(&self, root: &Path) -> RefreshReply {
        if !(self.roots)().iter().any(|configured| {
            dunce::simplified(configured) == dunce::simplified(root)
                || crate::api::mutation_path_in_scope(
                    dunce::simplified(configured),
                    dunce::simplified(root),
                )
        }) {
            return RefreshReply::Busy;
        }
        let (reply, received) = mpsc::sync_channel(1);
        if self
            .commands
            .try_send(Command::Refresh {
                root: root.into(),
                reply,
            })
            .is_err()
        {
            return RefreshReply::Busy;
        }
        received
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(RefreshReply::Busy)
    }

    fn force(&self, root: &Path, completion: ReconcileCompletion) -> Option<u64> {
        if !(self.roots)().iter().any(|configured| configured == root) {
            return None;
        }
        let (reply, received) = mpsc::sync_channel(1);
        if self
            .commands
            .try_send(Command::Force {
                root: root.into(),
                reply,
                completion,
            })
            .is_err()
        {
            return None;
        }
        received.recv_timeout(Duration::from_secs(2)).ok().flatten()
    }
}

/// Create a proxy and its bounded command queue. The returned future must be
/// driven on a dedicated runtime after the transport has authenticated peers.
pub fn channel(roots: Vec<PathBuf>) -> (Arc<Proxy>, ProxyCommands) {
    channel_dynamic(move || roots.clone())
}

pub fn channel_dynamic(
    roots: impl Fn() -> Vec<PathBuf> + Send + Sync + 'static,
) -> (Arc<Proxy>, ProxyCommands) {
    let (commands, receiver) = async_mpsc::channel(MAX_PENDING);
    let roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync> = Arc::new(roots);
    let session = Arc::new(RwLock::new(None));
    (
        Arc::new(Proxy {
            roots: roots.clone(),
            commands,
            session: session.clone(),
            requires_session: false,
            direct_slots: Arc::new(tokio::sync::Semaphore::new(4)),
        }),
        ProxyCommands {
            receiver,
            roots,
            next_epoch: 0,
            discovered: None,
            session,
            next_connection: 0,
        },
    )
}

/// Trust configured roots only while the authenticated indexer is connected.
/// The fallback supports older peers that predate root advertisements.
pub fn channel_discovered(
    fallback: impl Fn() -> Vec<PathBuf> + Send + Sync + 'static,
) -> (Arc<Proxy>, ProxyCommands) {
    let roots = Arc::new(RwLock::new(Vec::new()));
    let shared = Arc::clone(&roots);
    let (mut proxy, mut commands) =
        channel_dynamic(move || shared.read().map(|roots| roots.clone()).unwrap_or_default());
    Arc::get_mut(&mut proxy)
        .expect("new proxy has one owner")
        .requires_session = true;
    commands.discovered = Some(DiscoveredRoots {
        shared: roots,
        fallback: Arc::new(fallback),
    });
    (proxy, commands)
}

struct DiscoveredRoots {
    shared: Arc<RwLock<Vec<PathBuf>>>,
    fallback: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
}

pub struct ProxyCommands {
    receiver: async_mpsc::Receiver<Command>,
    roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    next_epoch: u64,
    discovered: Option<DiscoveredRoots>,
    session: Arc<RwLock<Option<(String, u64)>>>,
    next_connection: u64,
}

fn validate_discovered_roots(roots: &[PathBuf]) -> io::Result<()> {
    if roots.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many indexer roots",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for root in roots {
        if !root.is_absolute()
            || root.as_os_str().len() > 32 * 1024
            || root.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
            || !seen.insert(root)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid indexer root advertisement",
            ));
        }
    }
    Ok(())
}

/// Reconnect without retaining requests from a disconnected indexer. Run on a
/// dedicated runtime: the public Refresh trait has synchronous admission calls.
pub async fn supervise(
    database: PathBuf,
    mut commands: ProxyCommands,
    on_event: impl Fn(StreamEvent) + Send + Sync + 'static,
    on_disconnect: impl Fn() + Send + Sync + 'static,
) {
    loop {
        match super::endpoint::connect(&database).await {
            Ok(stream) => {
                let _ = run_session(stream, &mut commands, &on_event).await;
                on_disconnect();
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(_) => {
                let retry = tokio::time::sleep(Duration::from_millis(250));
                tokio::pin!(retry);
                loop {
                    tokio::select! {
                        _ = &mut retry => break,
                        command = commands.receiver.recv() => match command {
                            Some(Command::PreviewPage { reply, .. }) => { let _ = reply.send(Err("indexer bridge disconnected".into())); }
                            Some(Command::ClaimScan { reply, .. }) => { let _ = reply.send(Err(io::Error::new(io::ErrorKind::NotConnected, "indexer bridge disconnected"))); }
                            Some(Command::Refresh { reply, .. }) => { let _ = reply.send(RefreshReply::Busy); }
                            Some(Command::Force { reply, completion, .. }) => {
                                let _ = reply.send(None);
                                let _ = completion.send(Err("indexer bridge disconnected".into()));
                            }
                            Some(Command::Reconcile { reply, completion, .. }) => {
                                let _ = reply.send(false);
                                let _ = completion.send(Err("indexer bridge disconnected".into()));
                            }
                            None => return,
                        }
                    }
                }
            }
        }
        if commands.receiver.is_closed() && commands.receiver.is_empty() {
            return;
        }
    }
}

/// Forward requests and provisional events for one connection. On loss, all
/// outstanding requests fail; no ticket from that connection survives it.
pub async fn run<S>(
    stream: S,
    mut commands: ProxyCommands,
    on_event: impl Fn(StreamEvent) + Send + Sync + 'static,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_session(stream, &mut commands, &on_event).await
}

async fn run_session<S>(
    stream: S,
    commands: &mut ProxyCommands,
    on_event: &(impl Fn(StreamEvent) + Send + Sync),
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let (mut reader, mut writer) = tokio::io::split(stream);
    let hello = tokio::time::timeout(
        Duration::from_secs(5),
        read_frame_async::<Response>(&mut reader),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "bridge handshake timed out"))??;
    let Response::Hello {
        instance,
        roots,
        reconcile,
    } = hello.message
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bridge did not send a handshake",
        ));
    };
    if hello.id != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid bridge handshake ID",
        ));
    }
    let mut fence = SessionFence::default();
    fence.attach(instance.clone())?;
    struct RootGuard {
        roots: Option<Arc<RwLock<Vec<PathBuf>>>>,
        session: Arc<RwLock<Option<(String, u64)>>>,
    }
    impl Drop for RootGuard {
        fn drop(&mut self) {
            let mut session = self.session.write().ok();
            if let Some(roots) = &self.roots
                && let Ok(mut roots) = roots.write()
            {
                roots.clear();
            }
            if let Some(session) = session.as_mut() {
                **session = None;
            }
        }
    }
    let connection = commands
        .next_connection
        .checked_add(1)
        .ok_or_else(|| io::Error::other("bridge connection IDs exhausted"))?;
    let shared_roots = if let Some(DiscoveredRoots { shared, fallback }) = &commands.discovered {
        let roots = roots
            .map(|roots| roots.into_iter().map(|root| root.root).collect())
            .unwrap_or_else(|| fallback());
        validate_discovered_roots(&roots)?;
        *shared
            .write()
            .map_err(|_| io::Error::other("bridge root lock unavailable"))? = roots;
        Some(Arc::clone(shared))
    } else {
        None
    };
    let _roots = RootGuard {
        roots: shared_roots,
        session: Arc::clone(&commands.session),
    };
    commands.next_connection = connection;
    *commands
        .session
        .write()
        .map_err(|_| io::Error::other("bridge session lock unavailable"))? =
        Some((instance.clone(), connection));
    // A restarted indexer can reuse its process-local generation numbers.
    // Offset each connection beyond every generation previously delivered by
    // this server, so tickets from the preceding connection cannot match.
    let epoch = commands.next_epoch;
    // A response may contain a full preview, so do not queue 64 full frames.
    let (received, mut responses) = async_mpsc::channel::<io::Result<Envelope<Response>>>(1);
    let _reader = AbortOnDrop(tokio::spawn(async move {
        loop {
            let response = read_frame_async::<Response>(&mut reader).await;
            let done = response.is_err();
            if received.send(response).await.is_err() || done {
                break;
            }
        }
    }));
    let mut pending = BTreeMap::<u64, Pending>::new();
    let mut next = 1u64;
    let mut commands_open = true;
    let result = async {
        loop {
            if !commands_open && pending.is_empty() { return Ok(()); }
            tokio::select! {
                command = commands.receiver.recv(), if commands_open => {
                    let Some(command) = command else { commands_open = false; continue; };
                    if pending.len() >= MAX_PENDING {
                        match command { Command::PreviewPage { reply, .. } => { let _ = reply.send(Err("preview bridge busy".into())); }, Command::Refresh { reply, .. } => { let _ = reply.send(RefreshReply::Busy); }, Command::Force { reply, .. } => { let _ = reply.send(None); }, Command::Reconcile { reply, .. } => { let _ = reply.send(false); }, Command::ClaimScan { reply, .. } => { let _ = reply.send(Err(io::Error::new(io::ErrorKind::WouldBlock, "bridge busy"))); } }
                        continue;
                    }
                    let id = next;
                    next = next.checked_add(1).ok_or_else(|| io::Error::other("bridge request IDs exhausted"))?;
                    let request = match command {
                        Command::PreviewPage { mut request, reply } => {
                            let Some(raw_generation) = request.generation.checked_sub(epoch) else {
                                let _ = reply.send(Err("stale preview generation".into()));
                                continue;
                            };
                            request.generation = raw_generation;
                            request.instance = instance.clone();
                            pending.insert(id, Pending::PreviewPage { reply, request: request.clone() });
                            Request::PreviewPage { request }
                        }
                        Command::Refresh { root, reply } => { pending.insert(id, Pending::Refresh(reply)); Request::Refresh { root: RootRequest { root } } }
                        Command::ClaimScan { root, instance: source, recovery, session, reply } => {
                            if session != (instance.clone(), connection) || reply.is_closed() {
                                let _ = reply.send(Err(io::Error::new(io::ErrorKind::BrokenPipe, "direct scan owner changed")));
                                continue;
                            }
                            pending.insert(id, Pending::ClaimScan(reply));
                            if recovery { Request::RecoverScan { root: RootRequest { root }, instance: source } } else { Request::ClaimScan { root: RootRequest { root }, instance: source } }
                        }
                        Command::Force { root, reply, completion } => {
                            fence.begin(id)?;
                            pending.insert(id, Pending::Force { reply: Some(reply), completion });
                            Request::Force { root: RootRequest { root } }
                        }
                        Command::Reconcile { root, path, reply, completion } => {
                            if !reconcile {
                                let _ = reply.send(false);
                                continue;
                            }
                            pending.insert(id, Pending::Reconcile { reply: Some(reply), completion });
                            Request::Reconcile { root: RootRequest { root }, path }
                        }
                    };
                    tokio::time::timeout(Duration::from_secs(5), write_frame_async(&mut writer, id, request)).await
                        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "bridge request timed out"))??;
                }
                response = responses.recv() => {
                    let Some(response) = response else { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "indexer bridge closed")); };
                    let response = response?;
                    match response.message {
                        Response::Event { mut event } if response.id == 0 => {
                            match event.as_ref() {
                                StreamEvent::Preview { instance: event_instance, root, .. } if event_instance == &instance && (commands.roots)().iter().any(|configured| dunce::simplified(configured) == dunce::simplified(root) || crate::api::mutation_path_in_scope(dunce::simplified(configured), dunce::simplified(root))) => {}
                                StreamEvent::Progress { roots } if roots.iter().all(|progress| (commands.roots)().iter().any(|configured| dunce::simplified(configured) == dunce::simplified(&progress.root) || crate::api::mutation_path_in_scope(dunce::simplified(configured), dunce::simplified(&progress.root)))) => {}
                                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected or stale bridge event")),
                            }
                            if let StreamEvent::Preview { generation, .. } = event.as_mut() {
                                *generation = epoch.checked_add(*generation).ok_or_else(|| io::Error::other("bridge generations exhausted"))?;
                                commands.next_epoch = commands.next_epoch.max(generation.checked_add(1).ok_or_else(|| io::Error::other("bridge generations exhausted"))?);
                            }
                            on_event(*event);
                        }
                        Response::Refresh { reply } => match pending.remove(&response.id) {
                            Some(Pending::Refresh(sender)) => { let _ = sender.send(reply); }
                            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown bridge refresh reply")),
                        },
                        Response::PreviewPage { page, error } => match pending.remove(&response.id) {
                            Some(Pending::PreviewPage { reply: sender, request }) => {
                                let result = match (page, error) {
                                    (Some(page), None) if valid_preview_page(&request, &page) => Ok(page),
                                    (None, Some(error)) => Err(error),
                                    _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid preview page reply")),
                                };
                                let _ = sender.send(result);
                            }
                            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown preview page reply")),
                        },
                        Response::ScanClaim { token, error } => match pending.remove(&response.id) {
                            Some(Pending::ClaimScan(reply)) => {
                                let result = match (token, error) {
                                    (Some(token), None) if token.valid() => Ok(token),
                                    (None, Some(message)) => Err(io::Error::other(message)),
                                    _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid direct scan claim reply")),
                                };
                                let _ = reply.send(result);
                            }
                            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown direct scan claim reply")),
                        },
                        Response::Force { generation } => {
                            let Some(Pending::Force { reply, .. }) = pending.get_mut(&response.id) else {
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown bridge force reply"));
                            };
                            let Some(reply) = reply.take() else { return Err(io::Error::new(io::ErrorKind::InvalidData, "duplicate bridge force reply")); };
                            if let Some(generation) = generation { fence.admit(response.id, generation)?; }
                            else { fence.reject(response.id); }
                            let mapped = generation.map(|generation| epoch.checked_add(generation).ok_or_else(|| io::Error::other("bridge generations exhausted"))).transpose()?;
                            if let Some(mapped) = mapped {
                                commands.next_epoch = commands.next_epoch.max(mapped.checked_add(1).ok_or_else(|| io::Error::other("bridge generations exhausted"))?);
                            }
                            let _ = reply.send(mapped);
                            if generation.is_none() {
                                pending.remove(&response.id);
                            }
                        }
                        Response::Reconcile { accepted } => {
                            let Some(Pending::Reconcile { reply, .. }) = pending.get_mut(&response.id) else {
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown bridge reconciliation reply"));
                            };
                            let Some(reply) = reply.take() else { return Err(io::Error::new(io::ErrorKind::InvalidData, "duplicate bridge reconciliation reply")); };
                            let _ = reply.send(accepted);
                            if !accepted { pending.remove(&response.id); }
                        }
                        Response::Reconciled { error } => {
                            match pending.remove(&response.id) {
                                Some(Pending::Reconcile { reply: None, completion }) => {
                                    let _ = completion.send(error.map_or(Ok(()), Err));
                                }
                                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected bridge reconciliation completion")),
                            }
                        }
                        Response::Completed { generation, error } => {
                            if !fence.finish(response.id, &instance, generation) {
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "stale bridge completion"));
                            }
                            let Some(Pending::Force { reply: None, completion }) = pending.remove(&response.id) else {
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown bridge completion"));
                            };
                            let _ = completion.send(error.map_or(Ok(()), Err));
                        }
                        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected bridge response")),
                    }
                }
            }
        }
    }.await;
    fence.disconnect();
    for (_, request) in pending {
        match request {
            Pending::PreviewPage { reply, .. } => {
                let _ = reply.send(Err("indexer bridge disconnected".into()));
            }
            Pending::Refresh(reply) => {
                let _ = reply.send(RefreshReply::Busy);
            }
            Pending::ClaimScan(reply) => {
                let _ = reply.send(Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "indexer bridge disconnected",
                )));
            }
            Pending::Force { reply, completion } => {
                if let Some(reply) = reply {
                    let _ = reply.send(None);
                }
                let _ = completion.send(Err("indexer bridge disconnected".into()));
            }
            Pending::Reconcile { reply, completion } => {
                if let Some(reply) = reply {
                    let _ = reply.send(false);
                }
                let _ = completion.send(Err("indexer bridge disconnected".into()));
            }
        }
    }
    result
}

/// A bridge reply is provisional data, but it must still be scoped to the
/// requested root and revision before it can reach a client.
pub(crate) fn valid_preview_page(
    request: &crate::api::PreviewDirectoryRequest,
    result: &crate::api::PreviewDirectoryPage,
) -> bool {
    let page = &result.page;
    let directory = &page.directory.entry;
    if page.watermark != request.revision
        || page.children.len() > request.limit as usize
        || request.after.is_some() && request.before.is_some()
        || request.directory.is_some_and(|id| id != directory.id)
        || (request.directory.is_none()
            && (directory.parent.is_some() || directory.path != request.root))
        || directory.kind != crate::snapshot::EntryKind::Directory
        || !directory.path.starts_with(&request.root)
        || result
            .ancestors
            .first()
            .is_none_or(|entry| entry != &page.directory)
        || result
            .ancestors
            .last()
            .is_none_or(|entry| entry.entry.parent.is_some() || entry.entry.path != request.root)
        || page
            .next
            .is_some_and(|id| page.children.last().map(|entry| entry.entry.id) != Some(id))
        || page
            .previous
            .is_some_and(|id| page.children.first().map(|entry| entry.entry.id) != Some(id))
    {
        return false;
    }
    if result
        .ancestors
        .iter()
        .any(|entry| !entry.entry.path.starts_with(&request.root))
        || result.ancestors.windows(2).any(|pair| {
            pair[0].entry.parent != Some(pair[1].entry.id)
                || pair[0].entry.path.parent() != Some(pair[1].entry.path.as_path())
        })
    {
        return false;
    }
    let mut children = std::collections::BTreeSet::new();
    page.children
        .windows(2)
        .all(|pair| pair[0].entry.id < pair[1].entry.id)
        && page.children.iter().all(|child| {
            child.entry.parent == Some(directory.id)
                && child.entry.path.parent() == Some(directory.path.as_path())
                && request.after.is_none_or(|id| child.entry.id > id)
                && request.before.is_none_or(|id| child.entry.id < id)
                && children.insert(child.entry.id)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::bridge::{IndexerControl, serve_indexer};
    use std::sync::Mutex;

    #[test]
    fn unavailable_scope_differs_from_connected_empty_scope() {
        let (proxy, commands) = channel_discovered(Vec::new);
        assert!(proxy.roots_if_available().is_none());
        *commands
            .discovered
            .as_ref()
            .unwrap()
            .shared
            .write()
            .unwrap() = vec![PathBuf::from("root")];
        assert!(proxy.roots_if_available().is_none());
        *proxy.session.write().unwrap() = Some(("fixture".into(), 1));
        assert_eq!(
            proxy.roots_if_available(),
            Some(vec![PathBuf::from("root")])
        );
        commands
            .discovered
            .as_ref()
            .unwrap()
            .shared
            .write()
            .unwrap()
            .clear();
        assert_eq!(proxy.roots_if_available(), Some(Vec::new()));
        *proxy.session.write().unwrap() = None;
        assert!(proxy.roots_if_available().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridged_direct_stream_invalidates_after_discovery() {
        bridged_direct_stream_invalidates(false, false, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridged_direct_stream_invalidates_when_indexer_disconnects() {
        bridged_direct_stream_invalidates(true, false, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_bridged_direct_stream_invalidates_after_discovery() {
        bridged_direct_stream_invalidates(false, true, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridged_direct_stream_invalidates_if_final_verification_fails() {
        bridged_direct_stream_invalidates(false, false, true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_bridged_direct_stream_forwards_follow_updates() {
        bridged_direct_stream_invalidates(false, true, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unshared_bridged_direct_stream_forwards_follow_updates() {
        bridged_direct_stream_invalidates(false, false, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_bridge_forced_refresh_preserves_first_fresh_batch() {
        shared_bridge_forced_refresh_first_batch(false, 1, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_bridge_forced_refresh_streams_directory_only_batch() {
        shared_bridge_forced_refresh_first_batch(true, 1, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_bridge_forced_refresh_streams_large_batches() {
        shared_bridge_forced_refresh_first_batch(false, 1024, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_connected_during_change_wait_can_force_a_fresh_scan() {
        shared_bridge_forced_refresh_first_batch(false, 1, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_connected_before_change_wait_can_force_a_fresh_scan() {
        shared_bridge_forced_refresh_first_batch(false, 1, 2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_reconnect_with_consumed_cursor_waits_for_explicit_refresh() {
        shared_bridge_forced_refresh_first_batch(false, 1, 3).await;
    }

    async fn shared_bridge_forced_refresh_first_batch(
        directory_only: bool,
        count: u64,
        wait_mode: u8,
    ) {
        use crate::api::direct_mft::{
            self, DirectQuery, DirectRestartState, DirectoryProgress, QueryPage,
        };
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct Source {
            root: PathBuf,
            emitted: bool,
            next: u64,
            count: u64,
            directory_only: bool,
            directory_sent: bool,
            scans: Arc<AtomicUsize>,
            valid: Arc<AtomicBool>,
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
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                limit: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if (self.directory_only && self.emitted) || self.next >= self.count {
                    return Ok(None);
                }
                self.emitted = true;
                self.scans.fetch_add(1, Ordering::AcqRel);
                if self.directory_only {
                    return Ok(Some(Vec::new()));
                }
                let end = (self.next + limit as u64).min(self.count);
                let entries = (self.next..end)
                    .map(|offset| {
                        let id = offset + 2;
                        let name = if self.count == 1 {
                            "fresh".to_owned()
                        } else {
                            format!("fresh-{offset}")
                        };
                        direct_mft::ObservedLink {
                            id,
                            parent_id: 1,
                            link: direct_mft::LinkIdentity {
                                parent: 1,
                                reference: id,
                                name: name.clone().into(),
                            },
                            observation: crate::scan::Observation {
                                path: self.root.join(name),
                                kind: crate::snapshot::EntryKind::File,
                                object: None,
                                links: Some(1),
                                bytes: crate::snapshot::ByteSizes {
                                    apparent: crate::snapshot::Bytes::Known(1),
                                    allocated: crate::snapshot::Bytes::Known(1),
                                },
                                observed_at: std::time::SystemTime::UNIX_EPOCH,
                                modified_at: None,
                                created_at: None,
                            },
                        }
                        .into_provisional_indexed()
                    })
                    .collect();
                self.next = end;
                Ok(Some(entries))
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                if !self.directory_only || !self.emitted || self.directory_sent {
                    return Ok(Vec::new());
                }
                self.directory_sent = true;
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
        struct Control {
            root: PathBuf,
            api: crate::api::Api,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(&self, _: &Path, _: ReconcileCompletion) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &Path) -> Option<super::super::DirectSource> {
                self.api.bridge_direct_source(root)
            }
            fn direct_roots(&self) -> Vec<super::super::DirectAnnouncement> {
                self.api.bridge_direct_roots().unwrap()
            }
            fn shared_direct_feed(&self) -> bool {
                true
            }
            fn direct_feed(
                &self,
                root: &Path,
                instance: &str,
            ) -> io::Result<Option<super::super::DirectFeed>> {
                self.api.bridge_direct_feed(root, instance)
            }
            fn reserve_direct_restart(
                &self,
                root: &Path,
                instance: &str,
            ) -> io::Result<Option<crate::api::BridgeDirectReservation>> {
                self.api.reserve_bridge_direct(root, instance).map(Some)
            }
            fn restart_direct(
                &self,
                root: &Path,
                instance: &str,
            ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
                self.api.bridge_restart_direct(root, instance)
            }
        }
        struct NoRoots;
        impl crate::api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let (lease, database) =
            crate::api::WriterLease::acquire_for_index(&root, &root.join("index.sqlite")).unwrap();
        let index = crate::index::Index::open(&database).unwrap();
        let indexer = crate::api::Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        let workers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let supervisor = crate::api::direct_supervisor::DirectSupervisor::start_with_interval(
            indexer.clone(),
            root.clone(),
            {
                let root = root.clone();
                let scans = scans.clone();
                let workers = workers.clone();
                move || {
                    let root = root.clone();
                    let scans = scans.clone();
                    let valid = Arc::new(AtomicBool::new(true));
                    let worker_valid = valid.clone();
                    let (sender, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
                        direct_mft::serve_direct_requests(
                            &mut Source {
                                root,
                                emitted: false,
                                next: 0,
                                count,
                                directory_only,
                                directory_sent: false,
                                scans,
                                valid: worker_valid,
                            },
                            requests,
                        );
                        Ok(())
                    })?;
                    sender.mark_test_observed();
                    workers.lock().unwrap().push((sender.clone(), valid));
                    Ok((sender, worker))
                }
            },
            Duration::from_secs(30),
        );
        let mut status = supervisor.subscribe();
        let mut first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let crate::api::direct_supervisor::DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        type TestWorkers =
            Arc<std::sync::Mutex<Vec<(direct_mft::DirectRequestSender, Arc<AtomicBool>)>>>;
        async fn first_change(
            workers: &TestWorkers,
            status: &mut tokio::sync::watch::Receiver<
                crate::api::direct_supervisor::DirectSupervisorStatus,
            >,
            first: &str,
        ) -> String {
            {
                let workers = workers.lock().unwrap();
                workers[0].0.mark_traversal_finished();
                workers[0].0.mark_test_change();
                workers[0].1.store(false, Ordering::Release);
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let crate::api::direct_supervisor::DirectSupervisorStatus::Ready {
                            instance,
                        } = status.borrow_and_update().clone()
                            && instance != first
                        {
                            break instance;
                        }
                        status.changed().await.unwrap();
                    }
                })
                .await
                .unwrap()
        }
        async fn second_change(
            workers: &TestWorkers,
            status: &mut tokio::sync::watch::Receiver<
                crate::api::direct_supervisor::DirectSupervisorStatus,
            >,
            second: &str,
        ) {
            {
                let workers = workers.lock().unwrap();
                workers[1].0.mark_test_change();
                workers[1].1.store(false, Ordering::Release);
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(&*status.borrow_and_update(), crate::api::direct_supervisor::DirectSupervisorStatus::WaitingForChanges { instance } if instance == second) { break; }
                    status.changed().await.unwrap();
                }
            }).await.unwrap();
        }
        if wait_mode == 1 {
            first = first_change(&workers, &mut status, &first).await;
            second_change(&workers, &mut status, &first).await;
        } else {
            indexer.start_background_direct(&root, &first).unwrap();
        }
        let (_previews, receiver) = super::super::PreviewPublisher::channel();
        let control = Arc::new(Control {
            root: root.clone(),
            api: indexer.clone(),
        });
        let _bridge =
            super::super::endpoint::listen(&database, Arc::new(lease), control, receiver).unwrap();
        let stream = super::super::endpoint::connect(&database).await.unwrap();
        let (proxy, commands) = channel_discovered(Vec::new);
        let mut actor = tokio::spawn(run(stream, commands, |_| {}));
        let mut server_api =
            crate::api::Api::new(crate::index::Index::open(&database).unwrap(), proxy.clone())
                .unwrap();
        let mut monitor = tokio::spawn(supervise_remote_direct(
            proxy,
            database.clone(),
            server_api.clone(),
        ));
        let mut current = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = server_api.bridge_direct_source(&root) {
                    break source.instance;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if wait_mode == 2 || wait_mode == 3 {
            let second = first_change(&workers, &mut status, &first).await;
            if wait_mode == 3 {
                indexer.start_background_direct(&root, &second).unwrap();
                let source = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Some(source) = server_api.bridge_direct_source(&root)
                            && source.instance != current
                            && !source.sender.startup_status().waiting_for_changes
                        {
                            break source;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                let _ = source.sender.scan_next(1, 1).await.unwrap();
                current = source.instance;
            }
            second_change(&workers, &mut status, &second).await;
            current = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(source) = server_api.bridge_direct_source(&root)
                        && (wait_mode == 3 || source.instance != current)
                        && source.sender.startup_status().waiting_for_changes
                    {
                        break source.instance;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        if wait_mode == 3 {
            actor.abort();
            let _ = actor.await;
            monitor.abort();
            let _ = monitor.await;
            server_api.stop();
            let stream = super::super::endpoint::connect(&database).await.unwrap();
            let (proxy, commands) = channel_discovered(Vec::new);
            actor = tokio::spawn(run(stream, commands, |_| {}));
            server_api =
                crate::api::Api::new(crate::index::Index::open(&database).unwrap(), proxy.clone())
                    .unwrap();
            monitor = tokio::spawn(supervise_remote_direct(
                proxy,
                database.clone(),
                server_api.clone(),
            ));
            current = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(source) = server_api.bridge_direct_source(&root)
                        && source.sender.startup_status().waiting_for_changes
                    {
                        break source.instance;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert_eq!(
                workers.lock().unwrap().len(),
                2,
                "reconnect must not restart the waiting generation"
            );
        }
        if wait_mode != 0 {
            let source = server_api.bridge_direct_source(&root).unwrap();
            assert!(source.sender.startup_status().waiting_for_changes);
            assert_eq!(
                source.sender.verify().await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        let listener = crate::api::ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(server_api.clone())
        .await
        .unwrap();
        let address = *listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (stop_listener, shutdown_listener) = tokio::sync::oneshot::channel();
        let listener_task = tokio::spawn(listener.serve(async {
            let _ = shutdown_listener.await;
        }));
        let client = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut stream = if wait_mode != 0 {
            assert!(matches!(
                client.resolve_direct_mft_directory(&root, 16).await,
                Err(crate::api::Error::DirectStarting { .. })
            ));
            let tracker =
                crate::loading::LoadingTracker::new(crate::loading::LoadingKind::RemoteMftRoot);
            let (selected, scope, stream) = tokio::time::timeout(
                Duration::from_secs(8),
                client.start_fresh_direct_mft(&root, &tracker, || false),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(selected, root);
            assert_eq!(scope, root);
            assert_ne!(stream.instance(), current);
            stream
        } else {
            let ticket = client.restart_direct_mft(&root, &current).await.unwrap();
            let replacement = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    match client
                        .direct_mft_restart_status(&ticket)
                        .await
                        .unwrap()
                        .state
                    {
                        DirectRestartState::Ready { instance } => break instance,
                        DirectRestartState::Pending => {
                            tokio::time::sleep(Duration::from_millis(20)).await
                        }
                        DirectRestartState::Failed { message } => {
                            panic!("restart failed: {message}")
                        }
                    }
                }
            })
            .await
            .unwrap();
            client
                .subscribe_restarted_direct_mft(&root, &replacement, &ticket)
                .await
                .unwrap()
        };
        let batch = tokio::time::timeout(Duration::from_secs(5), stream.recv())
            .await
            .unwrap()
            .unwrap();
        if directory_only {
            assert!(
                matches!(batch, crate::api::direct_live::DirectLiveEvent::Batch { sequence: 1, entries, directories } if entries.is_empty() && directories.len() == 1 && directories[0].id == crate::snapshot::EntryId(1))
            );
        } else if count == 1 {
            assert!(
                matches!(batch, crate::api::direct_live::DirectLiveEvent::Batch { sequence: 1, entries, .. } if entries.len() == 1 && entries[0].entry.path == root.join("fresh"))
            );
        } else {
            let mut ids = Vec::new();
            let mut largest = 0;
            let mut next = batch;
            loop {
                match next {
                    crate::api::direct_live::DirectLiveEvent::Batch { entries, .. } => {
                        largest = largest.max(entries.len());
                        ids.extend(entries.into_iter().map(|entry| entry.entry.id.0));
                    }
                    crate::api::direct_live::DirectLiveEvent::Finished { .. } => break,
                    crate::api::direct_live::DirectLiveEvent::Invalidated { .. } => {
                        panic!("unexpected invalidation")
                    }
                }
                next = tokio::time::timeout(Duration::from_secs(5), stream.recv())
                    .await
                    .unwrap()
                    .unwrap();
            }
            assert_eq!(ids, (2..count + 2).collect::<Vec<_>>());
            assert!(largest > 512, "largest batch: {largest}");
        }
        assert!(scans.load(Ordering::Acquire) >= if wait_mode != 0 { 1 } else { 2 });
        assert!(index.read().unwrap().roots().unwrap().is_empty());
        drop(stream);
        stop_listener.send(()).unwrap();
        listener_task.await.unwrap().unwrap();
        server_api.stop();
        monitor.abort();
        actor.abort();
        supervisor.shutdown().await;
    }

    async fn bridged_direct_stream_invalidates(
        disconnect: bool,
        shared: bool,
        fail_at_end: bool,
        follow: bool,
    ) {
        use crate::api::direct_mft::{DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct Source {
            valid: Arc<AtomicBool>,
            verifies: Arc<AtomicUsize>,
            fail_at_end: bool,
            follow: Arc<AtomicBool>,
            root: PathBuf,
            delayed_updates: bool,
            update_attempts: usize,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                self.verifies.fetch_add(1, Ordering::SeqCst);
                if self.valid.load(Ordering::SeqCst) {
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
                if self.fail_at_end {
                    self.valid.store(false, Ordering::SeqCst);
                }
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn follow_next(
                &mut self,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if !self.follow.swap(false, Ordering::SeqCst) {
                    return Ok(None);
                }
                use crate::api::direct_mft::{LinkIdentity, ObservedLink};
                use crate::snapshot::{ByteSizes, Bytes, EntryKind};
                let path = self.root.join("follow");
                Ok(Some(vec![
                    ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: "follow".into(),
                        },
                        observation: crate::scan::Observation {
                            path,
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
                    .into_provisional_indexed(),
                ]))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                if self.delayed_updates {
                    self.update_attempts += 1;
                    if self.update_attempts <= 2 {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    if self.update_attempts == 3 {
                        return Ok(vec![DirectoryProgress {
                            id: crate::snapshot::EntryId(1),
                            descendants: crate::snapshot::Counts::default(),
                            subtree_bytes: crate::snapshot::ByteSizes {
                                apparent: crate::snapshot::Bytes::Partial(5),
                                allocated: crate::snapshot::Bytes::Unknown,
                            },
                        }]);
                    }
                }
                Ok(Vec::new())
            }
        }
        struct Control {
            root: PathBuf,
            source: super::super::DirectSource,
            indexer_api: Option<crate::api::Api>,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(&self, _: &Path, _: ReconcileCompletion) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &Path) -> Option<super::super::DirectSource> {
                (root == self.root).then(|| self.source.clone())
            }
            fn direct_roots(&self) -> Vec<super::super::DirectAnnouncement> {
                vec![super::super::DirectAnnouncement {
                    root: self.root.clone(),
                    instance: self.source.instance.clone(),
                    startup: self.source.sender.startup_status(),
                }]
            }
            fn shared_direct_feed(&self) -> bool {
                self.indexer_api.is_some()
            }
            fn direct_feed(
                &self,
                root: &Path,
                instance: &str,
            ) -> io::Result<Option<super::super::DirectFeed>> {
                match &self.indexer_api {
                    Some(api) => api.bridge_direct_feed(root, instance),
                    None => Ok(None),
                }
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let (lease, database) =
            crate::api::WriterLease::acquire_for_index(&root, &root.join("index.sqlite")).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let verifies = Arc::new(AtomicUsize::new(0));
        let source_valid = valid.clone();
        let source_verifies = verifies.clone();
        let follow_requested = Arc::new(AtomicBool::new(false));
        let source_follow = follow_requested.clone();
        let source_root = root.clone();
        let (sender, worker) = crate::api::direct_mft::spawn_direct_worker(4, move |requests| {
            crate::api::direct_mft::serve_direct_requests(
                &mut Source {
                    valid: source_valid,
                    verifies: source_verifies,
                    fail_at_end,
                    follow: source_follow,
                    root: source_root,
                    delayed_updates: follow && !shared,
                    update_attempts: 0,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        sender.mark_test_observed();
        struct NoRoots;
        impl crate::api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
        }
        let indexer_api = if shared {
            let api = crate::api::Api::new(
                crate::index::Index::open(&database).unwrap(),
                Arc::new(NoRoots),
            )
            .unwrap();
            let instance = api.attach_direct(root.clone(), sender.clone()).unwrap();
            api.start_background_direct(&root, &instance).unwrap();
            Some((api, instance))
        } else {
            None
        };
        let control = Arc::new(Control {
            root: root.clone(),
            source: super::super::DirectSource {
                instance: indexer_api
                    .as_ref()
                    .map_or_else(|| "b".repeat(32), |(_, instance)| instance.clone()),
                sender: sender.clone(),
            },
            indexer_api: indexer_api.map(|(api, _)| api),
        });
        let (_previews, receiver) = super::super::PreviewPublisher::channel();
        let _bridge =
            super::super::endpoint::listen(&database, Arc::new(lease), control, receiver).unwrap();
        let stream = super::super::endpoint::connect(&database).await.unwrap();
        let (proxy, commands) = channel_discovered(Vec::new);
        let actor = tokio::spawn(run(stream, commands, |_| {}));
        let api =
            crate::api::Api::new(crate::index::Index::open(&database).unwrap(), proxy.clone())
                .unwrap();
        let monitor = tokio::spawn(supervise_remote_direct(
            proxy,
            database.clone(),
            api.clone(),
        ));
        let instance = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = api.bridge_direct_source(&root) {
                    break source.instance;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let listener = crate::api::ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = listener.addresses()[0];
        let server = tokio::spawn(listener.serve(std::future::pending()));
        let client = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut subscription = client.subscribe_direct_mft(&root, &instance).await.unwrap();
        if fail_at_end {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                    .await
                    .unwrap(),
                Err(crate::api::Error::DirectResnapshot)
            ));
            drop(subscription);
            api.stop();
            server.abort();
            monitor.abort();
            actor.abort();
            sender.shutdown();
            worker.join().unwrap().unwrap();
            return;
        }
        if follow && !shared {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                    .await.unwrap().unwrap(),
                crate::api::direct_live::DirectLiveEvent::Batch { entries, directories, .. }
                    if entries.is_empty() && directories.len() == 1
                        && directories[0].subtree_bytes.apparent == crate::snapshot::Bytes::Partial(5)
            ));
        }
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                .await
                .unwrap()
                .unwrap(),
            crate::api::direct_live::DirectLiveEvent::Finished { .. }
        ));
        if follow {
            follow_requested.store(true, Ordering::SeqCst);
            let event = tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(event, crate::api::direct_live::DirectLiveEvent::Batch { entries, .. } if entries.len() == 1 && entries[0].entry.path == root.join("follow"))
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(650), subscription.recv())
                .await
                .is_err(),
            "completed stream closed before its source changed"
        );
        let before = verifies.load(Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(3), async {
            while verifies.load(Ordering::SeqCst) == before {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("bridge did not continue verifying after discovery");
        if disconnect {
            actor.abort();
        } else {
            valid.store(false, Ordering::SeqCst);
        }
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                .await
                .unwrap(),
            Err(crate::api::Error::DirectResnapshot)
        ));
        if disconnect {
            tokio::time::timeout(Duration::from_secs(5), async {
                while api.bridge_direct_source(&root).is_some() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("disconnected indexer remained registered");
        }
        drop(subscription);
        api.stop();
        server.abort();
        monitor.abort();
        actor.abort();
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn slow_remote_restart_does_not_block_other_roots() {
        use crate::api::direct_mft::{DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, Ordering},
        };
        struct Source;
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
                Ok(QueryPage {
                    entries: Vec::new(),
                    next: None,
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
                Err(io::ErrorKind::NotFound.into())
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        struct Control {
            sources: Mutex<BTreeMap<PathBuf, super::super::DirectSource>>,
            slow: PathBuf,
            entered: Arc<AtomicBool>,
            admissions: Arc<std::sync::atomic::AtomicUsize>,
            restart_frames: Arc<std::sync::atomic::AtomicUsize>,
            pending: Mutex<Option<tokio::sync::oneshot::Sender<io::Result<String>>>>,
        }
        impl IndexerControl for Control {
            fn observe_restart_frame(&self) {
                self.restart_frames.fetch_add(1, Ordering::AcqRel);
            }
            fn roots(&self) -> Vec<PathBuf> {
                self.sources.lock().unwrap().keys().cloned().collect()
            }
            fn refresh(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(&self, _: &Path, _: ReconcileCompletion) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &Path) -> Option<super::super::DirectSource> {
                self.sources.lock().unwrap().get(root).cloned()
            }
            fn direct_roots(&self) -> Vec<super::super::DirectAnnouncement> {
                self.sources
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(root, source)| super::super::DirectAnnouncement {
                        root: root.clone(),
                        instance: source.instance.clone(),
                        startup: source.sender.startup_status(),
                    })
                    .collect()
            }
            fn restart_direct(
                &self,
                root: &Path,
                expected: &str,
            ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
                let mut sources = self.sources.lock().unwrap();
                let source = sources
                    .get_mut(root)
                    .filter(|source| source.instance == expected)
                    .ok_or(io::ErrorKind::NotFound)?;
                self.admissions.fetch_add(1, Ordering::AcqRel);
                let (send, receive) = tokio::sync::oneshot::channel();
                if root == self.slow {
                    *self.pending.lock().unwrap() = Some(send);
                    self.entered.store(true, Ordering::Release);
                } else {
                    source.instance = "c".repeat(32);
                    send.send(Ok(source.instance.clone())).unwrap();
                }
                Ok(receive)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let slow = temp.path().join("a-slow");
        let fast = temp.path().join("z-fast");
        std::fs::create_dir(&slow).unwrap();
        std::fs::create_dir(&fast).unwrap();
        let slow = dunce::canonicalize(slow).unwrap();
        let fast = dunce::canonicalize(fast).unwrap();
        let (lease, database) = crate::api::WriterLease::acquire_for_index(
            temp.path(),
            &temp.path().join("index.sqlite"),
        )
        .unwrap();
        let mut workers = Vec::new();
        let mut sources = BTreeMap::new();
        for root in [&slow, &fast] {
            let (sender, worker) = crate::api::direct_mft::spawn_direct_worker(4, |requests| {
                crate::api::direct_mft::serve_direct_requests(&mut Source, requests);
                Ok(())
            })
            .unwrap();
            sender.mark_test_observed();
            sources.insert(
                root.clone(),
                super::super::DirectSource {
                    instance: "b".repeat(32),
                    sender: sender.clone(),
                },
            );
            workers.push((sender, worker));
        }
        let entered = Arc::new(AtomicBool::new(false));
        let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let restart_frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let control = Arc::new(Control {
            sources: Mutex::new(sources),
            slow: slow.clone(),
            entered: entered.clone(),
            admissions: admissions.clone(),
            restart_frames: restart_frames.clone(),
            pending: Mutex::new(None),
        });
        let (_publisher, previews) = super::super::PreviewPublisher::channel();
        let (progress, progress_receiver) =
            tokio::sync::watch::channel(std::collections::BTreeMap::new());
        let _listener = super::super::endpoint::listen_with_progress(
            &database,
            Arc::new(lease),
            control.clone(),
            previews,
            Some(progress_receiver),
        )
        .unwrap();
        let stream = super::super::endpoint::connect(&database).await.unwrap();
        let (proxy, commands) = channel_discovered(Vec::new);
        let actor = tokio::spawn(run(stream, commands, |_| {}));
        let api =
            crate::api::Api::new(crate::index::Index::open(&database).unwrap(), proxy.clone())
                .unwrap();
        let monitor = tokio::spawn(supervise_remote_direct(
            proxy,
            database.clone(),
            api.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while api.bridge_direct_source(&slow).is_none()
                || api.bridge_direct_source(&fast).is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let slow_id = api.bridge_direct_source(&slow).unwrap().instance;
        let fast_id = api.bridge_direct_source(&fast).unwrap().instance;
        let slow_result = api.bridge_restart_direct(&slow, &slow_id).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let fast_result = api.bridge_restart_direct(&fast, &fast_id).unwrap();
        let replacement = tokio::time::timeout(Duration::from_secs(3), fast_result)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_ne!(replacement, fast_id);
        actor.abort();
        let _ = actor.await;
        assert!(
            tokio::time::timeout(Duration::from_secs(3), slow_result)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        monitor.abort();
        let _ = monitor.await;
        entered.store(false, Ordering::Release);
        let (proxy, commands) = channel_discovered(Vec::new);
        let disconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let actor = tokio::spawn(supervise(database.clone(), commands, |_| {}, {
            let disconnects = disconnects.clone();
            move || {
                disconnects.fetch_add(1, Ordering::AcqRel);
            }
        }));
        let api =
            crate::api::Api::new(crate::index::Index::open(&database).unwrap(), proxy.clone())
                .unwrap();
        let monitor = tokio::spawn(supervise_remote_direct(
            proxy.clone(),
            database.clone(),
            api.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !entered.load(Ordering::Acquire) || api.bridge_direct_source(&fast).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(api.bridge_direct_source(&slow).is_none());
        let old_session = proxy.session.read().unwrap().clone().unwrap();
        let old_completion = control.pending.lock().unwrap().take().unwrap();
        let stale_token: super::super::ScanToken =
            serde_json::from_str(&format!("\"{}\"", "f".repeat(32))).unwrap();
        let old_source = "b".repeat(32);
        // Construct the future under the old session but do not poll it yet.
        let stale = proxy.restart_direct_for(
            &database,
            &slow,
            &old_source,
            &stale_token,
            Some(&old_session),
        );
        entered.store(false, Ordering::Release);
        let bad_progress = crate::api::Progress {
            root: temp.path().join("unconfigured"),
            phase: crate::api::RefreshPhase::Scanning,
            observed: 0,
            issues: 0,
            message: None,
            loading: None,
        };
        progress.send_modify(|roots| {
            roots.insert(bad_progress.root.clone(), Arc::new(bad_progress));
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while disconnects.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        progress.send_modify(|roots| roots.clear());
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let current = proxy.session.read().unwrap().clone();
                if current
                    .as_ref()
                    .is_some_and(|session| session != &old_session)
                    && entered.load(Ordering::Acquire)
                    && api.bridge_direct_source(&fast).is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let before = admissions.load(Ordering::Acquire);
        let frames_before = restart_frames.load(Ordering::Acquire);
        assert!(stale.await.is_err());
        assert_eq!(admissions.load(Ordering::Acquire), before);
        assert_eq!(restart_frames.load(Ordering::Acquire), frames_before);
        // A current-session request with the same invalid token must reach
        // the server and be rejected there, proving the frame counter works.
        let current = proxy.session.read().unwrap().clone().unwrap();
        assert!(
            proxy
                .restart_direct_for(&database, &slow, &old_source, &stale_token, Some(&current))
                .await
                .is_err()
        );
        assert_eq!(restart_frames.load(Ordering::Acquire), frames_before + 1);
        {
            let mut sources = control.sources.lock().unwrap();
            sources.get_mut(&slow).unwrap().instance = "d".repeat(32);
        }
        // A restart accepted before disconnect may still finish. The new
        // session must discard its old reply and attach the new generation.
        let _ = old_completion.send(Ok("d".repeat(32)));
        tokio::time::timeout(Duration::from_secs(5), async {
            while api.bridge_direct_source(&slow).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        actor.abort();
        let _ = actor.await;
        monitor.abort();
        let _ = monitor.await;
        for (sender, worker) in workers {
            sender.shutdown();
            worker.join().unwrap().unwrap();
        }
    }

    #[test]
    fn direct_proxy_rejects_bad_limits_and_escaped_results() {
        use crate::snapshot::{ByteSizes, Bytes, EntryId, EntryKind};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        assert!(
            DirectExpectation::new(&DirectOperation::Scan {
                max_work: 0,
                limit: 1
            })
            .is_err()
        );
        assert!(DirectExpectation::new(&DirectOperation::Updates { limit: 1025 }).is_err());
        assert!(DirectExpectation::new(&DirectOperation::Follow { limit: 0 }).is_err());
        assert!(DirectExpectation::new(&DirectOperation::Follow { limit: 1025 }).is_err());
        assert!(
            DirectExpectation::Verify
                .validate(&root, &DirectResult::Scan { entries: None })
                .is_err()
        );
        let result = DirectResult::Lookup {
            observation: super::super::WireObservation {
                path: root.join("..").join("outside"),
                kind: EntryKind::File,
                object: None,
                links: None,
                bytes: ByteSizes {
                    apparent: Bytes::Known(0),
                    allocated: Bytes::Unknown,
                },
                observed_at: std::time::SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        };
        assert!(DirectExpectation::Lookup.validate(&root, &result).is_err());
        let result = DirectResult::Updates {
            directories: vec![crate::api::direct_mft::DirectoryProgress {
                id: EntryId(1),
                descendants: Default::default(),
                subtree_bytes: ByteSizes {
                    apparent: Bytes::Known(0),
                    allocated: Bytes::Unknown,
                },
            }],
        };
        assert!(
            DirectExpectation::Updates { limit: 1 }
                .validate(&root, &result)
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_proxy_fences_and_cancels_its_own_connection() {
        use crate::api::direct_mft::{DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, Ordering},
        };
        struct Source {
            root: PathBuf,
            scanned: bool,
            busy: Arc<AtomicBool>,
            entered: Arc<AtomicBool>,
            cancelled: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            block_scan: Arc<AtomicBool>,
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
                stop: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                if self.busy.load(Ordering::Acquire) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.entered.store(true, Ordering::Release);
                while !self.release.load(Ordering::Acquire) && stop().is_continue() {
                    std::thread::sleep(Duration::from_millis(5));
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
                stop: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if self.block_scan.load(Ordering::Acquire) {
                    self.entered.store(true, Ordering::Release);
                    while stop().is_continue() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    self.cancelled.store(true, Ordering::Release);
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if self.scanned {
                    return Ok(None);
                }
                self.scanned = true;
                use crate::snapshot::{
                    ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
                };
                let sizes = ByteSizes {
                    apparent: Bytes::Known(42),
                    allocated: Bytes::Unknown,
                };
                Ok(Some(vec![crate::index::IndexedEntry {
                    entry: Entry {
                        id: EntryId(2),
                        parent: Some(EntryId(1)),
                        path: self.root.join("fresh"),
                        kind: EntryKind::File,
                        object: None,
                        observed_bytes: sizes,
                        subtree_bytes: ByteSizes {
                            apparent: Bytes::Partial(42),
                            allocated: Bytes::Unknown,
                        },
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
                }]))
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        struct Control {
            root: PathBuf,
            source: std::sync::Mutex<super::super::DirectSource>,
            stall_restart: Arc<AtomicBool>,
            restart_entered: Arc<AtomicBool>,
            pending_restart:
                std::sync::Mutex<Option<tokio::sync::oneshot::Sender<io::Result<String>>>>,
        }
        impl IndexerControl for Control {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
            fn force(&self, _: &Path, _: ReconcileCompletion) -> Option<u64> {
                None
            }
            fn direct_source(&self, root: &Path) -> Option<super::super::DirectSource> {
                (root == self.root).then(|| self.source.lock().unwrap().clone())
            }
            fn direct_roots(&self) -> Vec<super::super::DirectAnnouncement> {
                let source = self.source.lock().unwrap();
                vec![super::super::DirectAnnouncement {
                    root: self.root.clone(),
                    instance: source.instance.clone(),
                    startup: source.sender.startup_status(),
                }]
            }
            fn restart_direct(
                &self,
                root: &Path,
                expected: &str,
            ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
                let mut source = self.source.lock().unwrap();
                if root != self.root || source.instance != expected {
                    return Err(io::ErrorKind::NotFound.into());
                }
                if self.stall_restart.load(Ordering::Acquire) {
                    let (reply, received) = tokio::sync::oneshot::channel();
                    *self.pending_restart.lock().unwrap() = Some(reply);
                    self.restart_entered.store(true, Ordering::Release);
                    return Ok(received);
                }
                source.instance = match expected.as_bytes().first() {
                    Some(b'b') => "c".repeat(32),
                    Some(b'c') => "d".repeat(32),
                    _ => "e".repeat(32),
                };
                let (reply, received) = tokio::sync::oneshot::channel();
                reply.send(Ok(source.instance.clone())).unwrap();
                Ok(received)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let (lease, database) = crate::api::WriterLease::acquire_for_index(
            temp.path(),
            &temp.path().join("index.sqlite"),
        )
        .unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let block_scan = Arc::new(AtomicBool::new(false));
        let stall_restart = Arc::new(AtomicBool::new(false));
        let restart_entered = Arc::new(AtomicBool::new(false));
        let (sender, worker) = crate::api::direct_mft::spawn_direct_worker(4, {
            let root = root.clone();
            let entered = entered.clone();
            let busy = busy.clone();
            let cancelled = cancelled.clone();
            let release = release.clone();
            let block_scan = block_scan.clone();
            move |requests| {
                crate::api::direct_mft::serve_direct_requests(
                    &mut Source {
                        root,
                        scanned: false,
                        busy,
                        entered,
                        cancelled,
                        release,
                        block_scan,
                    },
                    requests,
                );
                Ok(())
            }
        })
        .unwrap();
        let (_publisher, previews) = super::super::PreviewPublisher::channel();
        let _listener = super::super::endpoint::listen(
            &database,
            Arc::new(lease),
            Arc::new(Control {
                root: root.clone(),
                source: std::sync::Mutex::new(super::super::DirectSource {
                    instance: "b".repeat(32),
                    sender: sender.clone(),
                }),
                stall_restart: stall_restart.clone(),
                restart_entered: restart_entered.clone(),
                pending_restart: std::sync::Mutex::new(None),
            }),
            previews,
        )
        .unwrap();
        let stream = super::super::endpoint::connect(&database).await.unwrap();
        let (proxy, commands) = channel_discovered(Vec::new);
        let actor = tokio::spawn(run(stream, commands, |_| {}));
        tokio::time::timeout(Duration::from_secs(2), async {
            while proxy.roots().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let advertised = proxy.direct_roots(&database).await.unwrap();
        assert_eq!(advertised.len(), 1);
        assert_eq!(advertised[0].root, root);
        assert_eq!(advertised[0].instance, "b".repeat(32));
        let mut stale_session = proxy.session.read().unwrap().clone().unwrap();
        stale_session.1 += 1;
        let (reply, received) = tokio::sync::oneshot::channel();
        proxy
            .commands
            .try_send(Command::ClaimScan {
                root: root.clone(),
                instance: "b".repeat(32),
                recovery: false,
                session: stale_session,
                reply,
            })
            .unwrap_or_else(|_| panic!("claim queue unavailable"));
        assert!(received.await.unwrap().is_err());
        assert!(matches!(
            proxy
                .direct(&database, &root, &"b".repeat(32), DirectOperation::Verify)
                .await
                .unwrap(),
            DirectResult::Verified
        ));
        busy.store(true, Ordering::Release);
        let error = proxy
            .direct(
                &database,
                &root,
                &"b".repeat(32),
                DirectOperation::Page {
                    directory: 1,
                    cursor: None,
                    max_work: 1,
                    limit: 1,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        busy.store(false, Ordering::Release);
        assert!(
            proxy
                .direct(&database, &root, &"c".repeat(32), DirectOperation::Verify)
                .await
                .is_err()
        );
        assert!(
            proxy
                .direct(
                    &database,
                    &root.join("outside"),
                    &"b".repeat(32),
                    DirectOperation::Verify
                )
                .await
                .is_err()
        );
        let task = tokio::spawn({
            let proxy = proxy.clone();
            let database = database.clone();
            let root = root.clone();
            async move {
                proxy
                    .direct(
                        &database,
                        &root,
                        &"b".repeat(32),
                        DirectOperation::Page {
                            directory: 1,
                            cursor: None,
                            max_work: 1,
                            limit: 1,
                        },
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            proxy
                .direct(&database, &root, &"b".repeat(32), DirectOperation::Verify)
                .await
                .unwrap(),
            DirectResult::Verified
        ));
        assert!(
            spawn_remote_direct_worker(
                proxy.clone(),
                database.clone(),
                root.clone(),
                "b".repeat(32)
            )
            .await
            .is_err()
        );
        sender.mark_test_observed();
        let monitor_stream = super::super::endpoint::connect(&database).await.unwrap();
        let (monitor_proxy, monitor_commands) = channel_discovered(Vec::new);
        let monitor_actor = tokio::spawn(run(monitor_stream, monitor_commands, |_| {}));
        let monitor_api = crate::api::Api::new(
            crate::index::Index::open(&database).unwrap(),
            monitor_proxy.clone(),
        )
        .unwrap();
        let monitor = tokio::spawn(supervise_remote_direct(
            monitor_proxy,
            database.clone(),
            monitor_api.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while monitor_api.bridge_direct_source(&root).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let old = monitor_api.bridge_direct_source(&root).unwrap().instance;
        let listener = crate::api::ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(monitor_api.clone())
        .await
        .unwrap();
        let address = *listener
            .addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (stop_http, shutdown_http) = tokio::sync::oneshot::channel();
        let http = tokio::spawn(listener.serve(async {
            let _ = shutdown_http.await;
        }));
        let client = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let progress =
            crate::loading::LoadingTracker::new(crate::loading::LoadingKind::RemoteMftRoot);
        let (_, _, mut subscription) = tokio::time::timeout(
            Duration::from_secs(8),
            client.start_fresh_direct_mft(&root, &progress, || false),
        )
        .await
        .unwrap()
        .unwrap();
        let batch = tokio::time::timeout(Duration::from_secs(5), subscription.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(batch, crate::api::direct_live::DirectLiveEvent::Batch { entries, .. }
            if entries.len() == 1 && entries[0].entry.path == root.join("fresh"))
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                .await
                .unwrap()
                .unwrap(),
            crate::api::direct_live::DirectLiveEvent::Finished { .. }
        ));
        let new = monitor_api.bridge_direct_source(&root).unwrap().instance;
        assert_ne!(old, new);
        assert!(monitor_api.bridge_restart_direct(&root, &old).is_err());
        drop(subscription);
        let _ = stop_http.send(());
        http.await.unwrap().unwrap();
        monitor_actor.abort();
        let _ = monitor_actor.await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while monitor_api.bridge_direct_source(&root).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        monitor.abort();
        let _ = monitor.await;
        let token = proxy
            .claim_scan_inner(&root, &"c".repeat(32), true)
            .await
            .unwrap();
        assert_eq!(
            proxy
                .restart_direct(&database, &root, &"c".repeat(32), &token)
                .await
                .unwrap(),
            "d".repeat(32)
        );
        let (relay, relay_worker) = spawn_remote_direct_worker(
            proxy.clone(),
            database.clone(),
            root.clone(),
            "d".repeat(32),
        )
        .await
        .unwrap();
        assert_eq!(
            relay.startup_status().continuity,
            crate::api::direct_mft::DirectContinuity::Observed
        );
        assert!(
            spawn_remote_direct_worker(
                proxy.clone(),
                database.clone(),
                root.clone(),
                "d".repeat(32)
            )
            .await
            .is_err()
        );
        let other_stream = super::super::endpoint::connect(&database).await.unwrap();
        let (other, other_commands) = channel_discovered(Vec::new);
        let other_actor = tokio::spawn(run(other_stream, other_commands, |_| {}));
        tokio::time::timeout(Duration::from_secs(2), async {
            while other.roots().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            spawn_remote_direct_worker(
                other.clone(),
                database.clone(),
                root.clone(),
                "d".repeat(32)
            )
            .await
            .is_err()
        );
        other_actor.abort();
        let _ = other_actor.await;
        relay.verify().await.unwrap();
        assert!(relay.scan_next(1, 1).await.unwrap().is_none());
        assert!(
            proxy
                .direct(
                    &database,
                    &root,
                    &"d".repeat(32),
                    DirectOperation::Scan {
                        max_work: 1,
                        limit: 1
                    }
                )
                .await
                .is_err()
        );
        assert!(
            spawn_remote_direct_worker(
                proxy.clone(),
                database.clone(),
                root.clone(),
                "d".repeat(32)
            )
            .await
            .is_err()
        );
        entered.store(false, Ordering::Release);
        cancelled.store(false, Ordering::Release);
        let relay_task = tokio::spawn({
            let relay = relay.clone();
            async move { relay.page(1, None, 1, 1).await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        relay_task.abort();
        let _ = relay_task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        entered.store(false, Ordering::Release);
        cancelled.store(false, Ordering::Release);
        block_scan.store(true, Ordering::Release);
        let pending = tokio::spawn({
            let relay = relay.clone();
            async move { relay.scan_next(1, 1).await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        actor.abort();
        let _ = actor.await;
        assert!(pending.await.unwrap().is_err());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        relay.shutdown();
        relay_worker.join().unwrap().unwrap();
        assert!(
            proxy
                .direct(&database, &root, &"d".repeat(32), DirectOperation::Verify)
                .await
                .is_err()
        );
        let recovery_stream = super::super::endpoint::connect(&database).await.unwrap();
        let (recovery_proxy, recovery_commands) = channel_discovered(Vec::new);
        let recovery_actor = tokio::spawn(run(recovery_stream, recovery_commands, |_| {}));
        let recovery_api = crate::api::Api::new(
            crate::index::Index::open(&database).unwrap(),
            recovery_proxy.clone(),
        )
        .unwrap();
        let recovery_monitor = tokio::spawn(supervise_remote_direct(
            recovery_proxy.clone(),
            database.clone(),
            recovery_api.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let sources = recovery_proxy
                    .direct_roots(&database)
                    .await
                    .unwrap_or_default();
                if sources
                    .iter()
                    .any(|source| source.instance == "e".repeat(32))
                    && recovery_api.bridge_direct_source(&root).is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        stall_restart.store(true, Ordering::Release);
        let current = recovery_api.bridge_direct_source(&root).unwrap().instance;
        let pending_restart = recovery_api.bridge_restart_direct(&root, &current).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !restart_entered.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        recovery_actor.abort();
        let _ = recovery_actor.await;
        assert!(
            tokio::time::timeout(Duration::from_secs(3), pending_restart)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while recovery_api.bridge_direct_source(&root).is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        recovery_monitor.abort();
        let _ = recovery_monitor.await;
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn preview_page_validation_rejects_wrong_revision_and_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let mut index = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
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
        index
            .accept(crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
        let child = crate::scan::Observation {
            path: root.join("child"),
            kind: crate::snapshot::EntryKind::File,
            ..observation.clone()
        };
        index
            .accept(crate::scan::ScanEvent::Observed(&child))
            .unwrap();
        let handle = index.publish(7, crate::index::Revision(0)).unwrap();
        let observed = handle.directory(None, None, None, 1).unwrap().unwrap();
        let request = crate::api::PreviewDirectoryRequest {
            instance: "test".into(),
            root,
            generation: 7,
            epoch: handle.epoch,
            revision: handle.revision,
            directory: None,
            after: None,
            before: None,
            limit: 1,
        };
        let mut result = crate::api::PreviewDirectoryPage {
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
        assert!(valid_preview_page(&request, &result));
        let mut past_child = request.clone();
        past_child.after = Some(result.page.children[0].entry.id);
        assert!(!valid_preview_page(&past_child, &result));
        // A root request must not accept a valid-looking descendant page.
        let mut descendant = result.page.children[0].clone();
        descendant.entry.kind = crate::snapshot::EntryKind::Directory;
        let mut wrong_directory = result.clone();
        wrong_directory.page.directory = descendant.clone();
        wrong_directory.page.children.clear();
        wrong_directory.page.next = None;
        wrong_directory.page.previous = None;
        wrong_directory.ancestors.insert(0, descendant);
        assert!(!valid_preview_page(&request, &wrong_directory));
        result.page.children.push(result.page.children[0].clone());
        assert!(!valid_preview_page(&request, &result));
        result.page.children.pop();
        result.page.children[0].entry.path = request.root.join("outside").join("child");
        assert!(!valid_preview_page(&request, &result));
        result.page.children[0].entry.path = request.root.join("child");
        result.page.watermark = crate::index::Revision(handle.revision.0 + 1);
        assert!(!valid_preview_page(&request, &result));
        result.page.watermark = handle.revision;
        result.ancestors.clear();
        assert!(!valid_preview_page(&request, &result));
    }

    struct Fake(Mutex<Option<ReconcileCompletion>>);

    #[tokio::test]
    async fn discovered_roots_are_bounded_and_cleared_on_disconnect() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        assert!(validate_discovered_roots(std::slice::from_ref(&root)).is_ok());
        assert!(validate_discovered_roots(&[root.clone(), root.clone()]).is_err());
        assert!(validate_discovered_roots(&[root.join("..").join("outside")]).is_err());
        for advertised in [true, false] {
            let (client, mut server) = tokio::io::duplex(4096);
            let fallback = root.clone();
            let (proxy, commands) = channel_discovered(move || vec![fallback.clone()]);
            assert!(proxy.roots().is_empty());
            let actor = tokio::spawn(run(client, commands, |_| {}));
            write_frame_async(
                &mut server,
                0,
                Response::Hello {
                    instance: "a".repeat(32),
                    roots: advertised.then(|| vec![RootRequest { root: root.clone() }]),
                    reconcile: false,
                },
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while proxy.roots().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(proxy.roots(), vec![root.clone()]);
            drop(server);
            assert!(actor.await.unwrap().is_err());
            assert!(proxy.roots().is_empty());
        }
    }

    impl IndexerControl for Fake {
        fn roots(&self) -> Vec<PathBuf> {
            vec!["/fixture".into()]
        }
        fn refresh(&self, _: &Path) -> RefreshReply {
            RefreshReply::Queued
        }
        fn force(&self, _: &Path, completion: ReconcileCompletion) -> Option<u64> {
            *self.0.lock().unwrap() = Some(completion);
            Some(19)
        }
    }

    #[tokio::test]
    async fn proxy_forwards_force_admission_and_completion() {
        let fake = Arc::new(Fake(Mutex::new(None)));
        let (_preview, receiver) = tokio::sync::watch::channel(super::super::PreviewUpdates::new());
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(serve_indexer(
            server,
            fake.clone(),
            "a".repeat(32),
            receiver,
        ));
        let (proxy, commands) = channel(vec!["/fixture".into()]);
        let actor = tokio::spawn(run(client, commands, |_| {}));
        let (completion, completed) = tokio::sync::oneshot::channel();
        let caller = std::thread::spawn(move || proxy.force(Path::new("/fixture"), completion));
        let generation = tokio::task::spawn_blocking(move || caller.join().unwrap())
            .await
            .unwrap();
        assert_eq!(generation, Some(19));
        fake.0.lock().unwrap().take().unwrap().send(Ok(())).unwrap();
        assert_eq!(completed.await.unwrap(), Ok(()));
        actor.abort();
        server.abort();
    }

    #[tokio::test]
    async fn proxy_forwards_scoped_reconciliation_and_fails_on_disconnect() {
        struct Reconciler {
            root: PathBuf,
            calls: Mutex<Vec<Option<PathBuf>>>,
            pending: Mutex<Option<ReconcileCompletion>>,
        }
        impl IndexerControl for Reconciler {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn refresh(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
            fn force(&self, _: &Path, _: ReconcileCompletion) -> Option<u64> {
                None
            }
            fn reconcile(
                &self,
                root: &Path,
                path: Option<&Path>,
                completion: ReconcileCompletion,
            ) -> bool {
                assert_eq!(root, self.root);
                self.calls.lock().unwrap().push(path.map(Path::to_owned));
                *self.pending.lock().unwrap() = Some(completion);
                true
            }
        }
        let root = std::env::temp_dir().join("zdirstat-bridge-reconcile");
        let fake = Arc::new(Reconciler {
            root: root.clone(),
            calls: Mutex::new(Vec::new()),
            pending: Mutex::new(None),
        });
        let (_preview, receiver) = tokio::sync::watch::channel(super::super::PreviewUpdates::new());
        let (client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(serve_indexer(
            server,
            fake.clone(),
            "a".repeat(32),
            receiver,
        ));
        let (proxy, commands) = channel(vec![root.clone()]);
        let actor = tokio::spawn(run(client, commands, |_| {}));
        let (completion, completed) = tokio::sync::oneshot::channel();
        let path = root.join("file");
        let caller = proxy.clone();
        let caller_root = root.clone();
        let caller_path = path.clone();
        assert!(
            tokio::task::spawn_blocking(move || caller.reconcile_path(
                &caller_root,
                &caller_path,
                completion
            ))
            .await
            .unwrap()
        );
        assert_eq!(*fake.calls.lock().unwrap(), vec![Some(path)]);
        fake.pending
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Ok(()))
            .unwrap();
        assert_eq!(completed.await.unwrap(), Ok(()));
        let (completion, _) = tokio::sync::oneshot::channel();
        assert!(!proxy.reconcile_path(&root, &root.join("..").join("outside"), completion));
        let (completion, completed) = tokio::sync::oneshot::channel();
        let caller = proxy.clone();
        let caller_root = root.clone();
        assert!(
            tokio::task::spawn_blocking(move || caller.reconcile(&caller_root, completion))
                .await
                .unwrap()
        );
        server.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), completed)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(actor.await.unwrap().is_err());

        // A raw authenticated peer must not bypass the proxy's scope check.
        let (_preview, receiver) = tokio::sync::watch::channel(super::super::PreviewUpdates::new());
        let (mut client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(serve_indexer(
            server,
            fake.clone(),
            "b".repeat(32),
            receiver,
        ));
        let _hello = read_frame_async::<Response>(&mut client).await.unwrap();
        write_frame_async(
            &mut client,
            1,
            Request::Reconcile {
                root: RootRequest { root: root.clone() },
                path: Some(root.join("..").join("outside")),
            },
        )
        .await
        .unwrap();
        let response = read_frame_async::<Response>(&mut client).await.unwrap();
        assert!(matches!(
            response.message,
            Response::Reconcile { accepted: false }
        ));
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn old_bridge_does_not_receive_unsupported_reconciliation_request() {
        let old: Response = serde_json::from_str(&format!(
            r#"{{"op":"hello","instance":"{}","roots":null}}"#,
            "a".repeat(32)
        ))
        .unwrap();
        assert!(matches!(
            &old,
            Response::Hello {
                reconcile: false,
                ..
            }
        ));
        let root = std::env::temp_dir().join("zdirstat-old-bridge");
        let (client, mut server) = tokio::io::duplex(4096);
        let (proxy, commands) = channel(vec![root.clone()]);
        let actor = tokio::spawn(run(client, commands, |_| {}));
        write_frame_async(&mut server, 0, old).await.unwrap();
        let (completion, _) = tokio::sync::oneshot::channel();
        let caller = proxy.clone();
        assert!(
            !tokio::task::spawn_blocking(move || caller.reconcile(&root, completion))
                .await
                .unwrap()
        );
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                read_frame_async::<Request>(&mut server)
            )
            .await
            .is_err()
        );
        actor.abort();
    }

    #[tokio::test]
    async fn proxy_fails_pending_refresh_when_connection_drops() {
        let fake = Arc::new(Fake(Mutex::new(None)));
        let (_preview, receiver) = tokio::sync::watch::channel(super::super::PreviewUpdates::new());
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(serve_indexer(server, fake, "a".repeat(32), receiver));
        let (proxy, commands) = channel(vec!["/fixture".into()]);
        let actor = tokio::spawn(run(client, commands, |_| {}));
        let (completion, completed) = tokio::sync::oneshot::channel();
        let caller = std::thread::spawn(move || proxy.force(Path::new("/fixture"), completion));
        assert_eq!(
            tokio::task::spawn_blocking(move || caller.join().unwrap())
                .await
                .unwrap(),
            Some(19)
        );
        server.abort();
        let _ = server.await;
        let result = tokio::time::timeout(Duration::from_secs(2), completed)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        assert!(actor.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn reconnect_does_not_reuse_a_refresh_generation() {
        let fake = Arc::new(Fake(Mutex::new(None)));
        let (_preview, receiver) = tokio::sync::watch::channel(super::super::PreviewUpdates::new());
        let (proxy, mut commands) = channel(vec!["/fixture".into()]);
        let mut generations = Vec::new();
        for instance in ["a", "b"] {
            let (client, server) = tokio::io::duplex(1024);
            let server = tokio::spawn(serve_indexer(
                server,
                fake.clone(),
                instance.repeat(32),
                receiver.clone(),
            ));
            let actor = tokio::spawn(async move {
                let _ = run_session(client, &mut commands, &|_| {}).await;
                commands
            });
            let (completion, completed) = tokio::sync::oneshot::channel();
            let caller_proxy = proxy.clone();
            let generation = tokio::task::spawn_blocking(move || {
                caller_proxy.force(Path::new("/fixture"), completion)
            })
            .await
            .unwrap()
            .unwrap();
            generations.push(generation);
            fake.0.lock().unwrap().take().unwrap().send(Ok(())).unwrap();
            assert_eq!(completed.await.unwrap(), Ok(()));
            server.abort();
            commands = actor.await.unwrap();
        }
        assert!(generations[1] > generations[0]);
    }

    #[tokio::test]
    async fn proxy_rejects_preview_from_a_different_instance() {
        let (client, mut server) = tokio::io::duplex(1024);
        let (_proxy, commands) = channel(vec!["/fixture".into()]);
        let delivered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = delivered.clone();
        let actor = tokio::spawn(run(client, commands, move |_| {
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        write_frame_async(
            &mut server,
            0,
            Response::Hello {
                instance: "a".repeat(32),
                roots: None,
                reconcile: false,
            },
        )
        .await
        .unwrap();
        let event = StreamEvent::Preview {
            generation: 1,
            instance: "b".repeat(32),
            base: crate::index::Revision(0),
            root: "/fixture".into(),
            snapshot: None,
            paged: None,
            problem: None,
        };
        write_frame_async(
            &mut server,
            0,
            Response::Event {
                event: Box::new(event),
            },
        )
        .await
        .unwrap();
        assert!(actor.await.unwrap().is_err());
        assert!(!delivered.load(std::sync::atomic::Ordering::SeqCst));
    }
}
