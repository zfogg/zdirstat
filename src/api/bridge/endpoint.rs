//! Local endpoint discovery and lifetime for a single index writer.

use sha2::{Digest, Sha256};
use std::{io, path::Path, sync::Arc};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{IndexerControl, RootRequest, SequencedPreview, serve_indexer_with_leases};
use crate::api::WriterLease;

pub trait LocalStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> LocalStream for T {}
pub type BoxedStream = Box<dyn LocalStream>;

fn identifier(database: &Path) -> io::Result<String> {
    let canonical = dunce::canonicalize(database)?;
    let encoded = serde_json::to_vec(&RootRequest { root: canonical }).map_err(io::Error::other)?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

#[cfg(unix)]
fn socket_path(database: &Path, create: bool) -> io::Result<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    // SAFETY: geteuid has no arguments or memory effects.
    let uid = unsafe { libc::geteuid() };
    let directory = std::path::PathBuf::from("/tmp").join(format!("zdirstat-bridge-{uid}"));
    if create {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .or_else(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
    }
    Ok(directory.join(format!("{}.sock", identifier(database)?)))
}

#[cfg(windows)]
fn pipe_name(database: &Path) -> io::Result<std::ffi::OsString> {
    Ok(format!(r"\\.\pipe\zdirstat-bridge-{}", identifier(database)?).into())
}

/// A listener owns its writer lease and aborts all sessions on drop.
pub struct Listener(tokio::task::JoinHandle<()>);
impl Drop for Listener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Start listening only after the index writer lease has been acquired.
pub fn listen(
    database: &Path,
    lease: Arc<WriterLease>,
    control: Arc<dyn IndexerControl>,
    previews: tokio::sync::watch::Receiver<Option<SequencedPreview>>,
) -> io::Result<Listener> {
    listen_with_progress(database, lease, control, previews, None)
}

pub fn listen_with_progress(
    database: &Path,
    lease: Arc<WriterLease>,
    control: Arc<dyn IndexerControl>,
    previews: tokio::sync::watch::Receiver<Option<SequencedPreview>>,
    progress: Option<
        tokio::sync::watch::Receiver<
            std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<crate::api::Progress>>,
        >,
    >,
) -> io::Result<Listener> {
    let mut bytes = [0u8; 16];
    super::super::listener::tls_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("cannot generate bridge instance"))?;
    let instance = hex::encode(bytes);
    #[cfg(unix)]
    let endpoint =
        super::unix::OwnedListener::bind_under_writer_lease(&socket_path(database, true)?, lease)?;
    #[cfg(windows)]
    let name = pipe_name(database)?;
    #[cfg(windows)]
    let first = super::windows::create(&name, true)?;
    let task = tokio::spawn(async move {
        let mut sessions = tokio::task::JoinSet::new();
        let leases = Arc::new(super::scan_lease::ScanLeases::default());
        #[cfg(windows)]
        let _lease = lease;
        #[cfg(windows)]
        let mut next = first;
        loop {
            while sessions.try_join_next().is_some() {}
            #[cfg(unix)]
            let stream: BoxedStream = match endpoint.accept().await {
                Ok(stream) => Box::new(stream),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => continue,
                Err(error) => {
                    eprintln!("zdirstat bridge accept: {error}");
                    break;
                }
            };
            #[cfg(windows)]
            let stream: BoxedStream = {
                if let Err(error) = next.connect().await {
                    eprintln!("zdirstat bridge accept: {error}");
                    break;
                }
                let replacement = match super::windows::create(&name, false) {
                    Ok(pipe) => pipe,
                    Err(error) => {
                        eprintln!("zdirstat bridge listener: {error}");
                        break;
                    }
                };
                Box::new(std::mem::replace(&mut next, replacement))
            };
            if sessions.len() >= 8 {
                drop(stream);
                continue;
            }
            let control = control.clone();
            let instance = instance.clone();
            let previews = previews.clone();
            let progress = progress.clone();
            let leases = leases.clone();
            sessions.spawn(async move {
                let _ = serve_indexer_with_leases(
                    stream, control, instance, previews, progress, leases,
                )
                .await;
            });
        }
    });
    Ok(Listener(task))
}

/// Connect to a local indexer and authenticate its operating-system identity.
pub async fn connect(database: &Path) -> io::Result<BoxedStream> {
    #[cfg(unix)]
    {
        Ok(Box::new(
            super::unix::connect_async(&socket_path(database, false)?).await?,
        ))
    }
    #[cfg(windows)]
    {
        let client =
            tokio::net::windows::named_pipe::ClientOptions::new().open(pipe_name(database)?)?;
        super::windows::authenticate_server(&client)?;
        Ok(Box::new(client))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::bridge::{Request, Response, read_frame_async, write_frame_async};
    use crate::api::{ReconcileCompletion, RefreshReply, RootRequest};

    struct Fake;
    impl IndexerControl for Fake {
        fn roots(&self) -> Vec<std::path::PathBuf> {
            vec!["/fixture".into()]
        }
        fn refresh(&self, _: &Path) -> RefreshReply {
            RefreshReply::Queued
        }
        fn force(&self, _: &Path, completion: ReconcileCompletion) -> Option<u64> {
            let _ = completion.send(Ok(()));
            Some(7)
        }
    }

    #[tokio::test]
    async fn authenticated_endpoint_delivers_force_completion() {
        let temp = tempfile::tempdir().unwrap();
        let (lease, database) =
            WriterLease::acquire_for_index(temp.path(), &temp.path().join("index.sqlite")).unwrap();
        let lease = Arc::new(lease);
        let (_previews, receiver) = tokio::sync::watch::channel(None);
        let _listener = listen(&database, lease.clone(), Arc::new(Fake), receiver.clone()).unwrap();
        assert!(listen(&database, lease, Arc::new(Fake), receiver).is_err());
        let mut client = connect(&database).await.unwrap();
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
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Force {
                generation: Some(7)
            }
        ));
        assert!(matches!(
            read_frame_async::<Response>(&mut client)
                .await
                .unwrap()
                .message,
            Response::Completed {
                generation: 7,
                error: None
            }
        ));
    }
}
