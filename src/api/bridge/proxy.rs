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
    Envelope, MAX_PENDING, Request, Response, SessionFence, read_frame_async, write_frame_async,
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
}

/// Synchronous admission interface. Its actor must run on a different thread
/// from the API runtime, because callers wait briefly for the admission reply.
pub struct Proxy {
    roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    commands: async_mpsc::Sender<Command>,
}

impl Refresh for Proxy {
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
        if !(self.roots)().iter().any(|configured| configured == root) {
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
    (
        Arc::new(Proxy {
            roots: roots.clone(),
            commands,
        }),
        ProxyCommands {
            receiver,
            roots,
            next_epoch: 0,
            discovered: None,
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
    let (proxy, mut commands) =
        channel_dynamic(move || shared.read().map(|roots| roots.clone()).unwrap_or_default());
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
                            Some(Command::Refresh { reply, .. }) => { let _ = reply.send(RefreshReply::Busy); }
                            Some(Command::Force { reply, completion, .. }) => {
                                let _ = reply.send(None);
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
    let Response::Hello { instance, roots } = hello.message else {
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
    struct RootGuard(Option<Arc<RwLock<Vec<PathBuf>>>>);
    impl Drop for RootGuard {
        fn drop(&mut self) {
            if let Some(roots) = &self.0
                && let Ok(mut roots) = roots.write()
            {
                roots.clear();
            }
        }
    }
    let _roots = if let Some(DiscoveredRoots { shared, fallback }) = &commands.discovered {
        let roots = roots
            .map(|roots| roots.into_iter().map(|root| root.root).collect())
            .unwrap_or_else(|| fallback());
        validate_discovered_roots(&roots)?;
        *shared
            .write()
            .map_err(|_| io::Error::other("bridge root lock unavailable"))? = roots;
        RootGuard(Some(Arc::clone(shared)))
    } else {
        RootGuard(None)
    };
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
                        match command { Command::PreviewPage { reply, .. } => { let _ = reply.send(Err("preview bridge busy".into())); }, Command::Refresh { reply, .. } => { let _ = reply.send(RefreshReply::Busy); }, Command::Force { reply, .. } => { let _ = reply.send(None); } }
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
                        Command::Force { root, reply, completion } => {
                            fence.begin(id)?;
                            pending.insert(id, Pending::Force { reply: Some(reply), completion });
                            Request::Force { root: RootRequest { root } }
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
                                StreamEvent::Preview { instance: event_instance, root, .. } if event_instance == &instance && (commands.roots)().contains(root) => {}
                                StreamEvent::Progress { roots } if roots.iter().all(|progress| (commands.roots)().contains(&progress.root)) => {}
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
            Pending::Force { reply, completion } => {
                if let Some(reply) = reply {
                    let _ = reply.send(None);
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
        let (_preview, receiver) = tokio::sync::watch::channel(None);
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
    async fn proxy_fails_pending_refresh_when_connection_drops() {
        let fake = Arc::new(Fake(Mutex::new(None)));
        let (_preview, receiver) = tokio::sync::watch::channel(None);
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
        let (_preview, receiver) = tokio::sync::watch::channel(None);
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
