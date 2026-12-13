//! Server-side request proxy for one authenticated indexer connection.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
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
    Refresh {
        root: PathBuf,
        reply: mpsc::SyncSender<RefreshReply>,
    },
    Force {
        root: PathBuf,
        reply: mpsc::SyncSender<Option<u64>>,
        completion: ReconcileCompletion,
    },
    PreviewPage {
        request: crate::api::ScanPreviewPageRequest,
        reply: tokio::sync::oneshot::Sender<Result<crate::api::ScanPreviewPage, String>>,
    },
}

enum Pending {
    Refresh(mpsc::SyncSender<RefreshReply>),
    Force {
        reply: Option<mpsc::SyncSender<Option<u64>>>,
        completion: ReconcileCompletion,
    },
    PreviewPage {
        expected: crate::api::ScanPreviewDescriptor,
        remote: crate::api::ScanPreviewDescriptor,
        reply: tokio::sync::oneshot::Sender<Result<crate::api::ScanPreviewPage, String>>,
    },
}

/// Synchronous admission interface. Its actor must run on a different thread
/// from the API runtime, because callers wait briefly for the admission reply.
pub struct Proxy {
    roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    commands: async_mpsc::Sender<Command>,
}

impl Refresh for Proxy {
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

    fn preview_page(
        &self,
        request: crate::api::ScanPreviewPageRequest,
        reply: tokio::sync::oneshot::Sender<Result<crate::api::ScanPreviewPage, String>>,
    ) -> bool {
        if !(self.roots)().contains(&request.preview.root) {
            return false;
        }
        self.commands
            .try_send(Command::PreviewPage { request, reply })
            .is_ok()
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
        },
    )
}

pub struct ProxyCommands {
    receiver: async_mpsc::Receiver<Command>,
    roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    next_epoch: u64,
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
                            Some(Command::Refresh { reply, .. }) => { let _ = reply.send(RefreshReply::Busy); }
                            Some(Command::Force { reply, completion, .. }) => {
                                let _ = reply.send(None);
                                let _ = completion.send(Err("indexer bridge disconnected".into()));
                            }
                            Some(Command::PreviewPage { reply, .. }) => {
                                let _ = reply.send(Err("indexer bridge disconnected".into()));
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
    let Response::Hello { instance } = hello.message else {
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
                        match command {
                            Command::Refresh { reply, .. } => { let _ = reply.send(RefreshReply::Busy); }
                            Command::Force { reply, completion, .. } => { let _ = reply.send(None); let _ = completion.send(Err("indexer bridge busy".into())); }
                            Command::PreviewPage { reply, .. } => { let _ = reply.send(Err("indexer bridge busy".into())); }
                        }
                        continue;
                    }
                    let id = next;
                    next = next.checked_add(1).ok_or_else(|| io::Error::other("bridge request IDs exhausted"))?;
                    let request = match command {
                        Command::Refresh { root, reply } => { pending.insert(id, Pending::Refresh(reply)); Request::Refresh { root: RootRequest { root } } }
                        Command::Force { root, reply, completion } => {
                            fence.begin(id)?;
                            pending.insert(id, Pending::Force { reply: Some(reply), completion });
                            Request::Force { root: RootRequest { root } }
                        }
                        Command::PreviewPage { mut request, reply } => {
                            let expected = request.preview.clone();
                            let Some(generation) = request.preview.generation.checked_sub(epoch) else {
                                let _ = reply.send(Err("preview belongs to an earlier indexer connection".into()));
                                continue;
                            };
                            request.preview.generation = generation;
                            request.preview.instance = instance.clone();
                            let remote = request.preview.clone();
                            pending.insert(id, Pending::PreviewPage { expected, remote, reply });
                            Request::PreviewPage { request }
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
                            if let StreamEvent::Preview { generation, instance: event_instance, base, root, paged, .. } = event.as_mut() {
                                if let Some(descriptor) = paged.as_ref()
                                    && (descriptor.instance != *event_instance
                                        || descriptor.generation != *generation
                                        || descriptor.base != *base
                                        || descriptor.root != *root)
                                {
                                    return Err(io::Error::new(io::ErrorKind::InvalidData, "inconsistent bridge preview descriptor"));
                                }
                                *generation = epoch.checked_add(*generation).ok_or_else(|| io::Error::other("bridge generations exhausted"))?;
                                if let Some(descriptor) = paged.as_mut() {
                                    descriptor.generation = *generation;
                                }
                                commands.next_epoch = commands.next_epoch.max(generation.checked_add(1).ok_or_else(|| io::Error::other("bridge generations exhausted"))?);
                            }
                            on_event(*event);
                        }
                        Response::Refresh { reply } => match pending.remove(&response.id) {
                            Some(Pending::Refresh(sender)) => { let _ = sender.send(reply); }
                            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown bridge refresh reply")),
                        },
                        Response::PreviewPage { page, error } => {
                            let Some(Pending::PreviewPage { expected, remote, reply }) = pending.remove(&response.id) else {
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown bridge preview page reply"));
                            };
                            let result = match (page, error) {
                                (Some(mut page), None) if page.preview == remote => {
                                    page.preview = expected;
                                    Ok(*page)
                                }
                                (None, Some(error)) => Err(error),
                                _ => Err("invalid bridge preview page reply".into()),
                            };
                            let _ = reply.send(result);
                        }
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
            Pending::Refresh(reply) => {
                let _ = reply.send(RefreshReply::Busy);
            }
            Pending::Force { reply, completion } => {
                if let Some(reply) = reply {
                    let _ = reply.send(None);
                }
                let _ = completion.send(Err("indexer bridge disconnected".into()));
            }
            Pending::PreviewPage { reply, .. } => {
                let _ = reply.send(Err("indexer bridge disconnected".into()));
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::bridge::{IndexerControl, serve_indexer};
    use std::sync::Mutex;

    struct Fake(Mutex<Option<ReconcileCompletion>>);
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

    #[tokio::test]
    async fn proxy_rejects_inconsistent_paged_preview_descriptor() {
        let (client, mut server) = tokio::io::duplex(4096);
        let (_proxy, commands) = channel(vec!["/fixture".into()]);
        let delivered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = delivered.clone();
        let actor = tokio::spawn(run(client, commands, move |_| {
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        let instance = "a".repeat(32);
        write_frame_async(
            &mut server,
            0,
            Response::Hello {
                instance: instance.clone(),
            },
        )
        .await
        .unwrap();
        let event = StreamEvent::Preview {
            generation: 1,
            instance: instance.clone(),
            base: crate::index::Revision(0),
            root: "/fixture".into(),
            snapshot: None,
            paged: Some(crate::api::ScanPreviewDescriptor {
                instance,
                producer: 1,
                generation: 2,
                epoch: 0,
                base: crate::index::Revision(0),
                revision: crate::index::Revision(1),
                root: "/fixture".into(),
            }),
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
