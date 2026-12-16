//! Socket-free, read-only access to a local MFT query worker.
use std::{
    io,
    path::{Path, PathBuf},
};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use std::{sync::Arc, time::Duration};

use super::{Api, Client, direct_supervisor::DirectCandidate};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use super::{Refresh, RefreshReply};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use crate::index::{Index, preview::PreviewDirectory};

/// Read existing local NTFS metadata without opening a network listener or
/// refreshing a persistent index.
pub struct LocalDirectMftSource {
    pub root: PathBuf,
}

struct LocalProgress<'a>(&'a dyn crate::loading::LoadingReporter);
impl crate::loading::LoadingReporter for LocalProgress<'_> {
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn set_progress(&self, mut progress: crate::loading::LoadingProgress) {
        use crate::loading::LoadingKind;
        progress.kind = match progress.kind {
            LoadingKind::RemoteMftRoot => LoadingKind::LocalMftRoot,
            LoadingKind::RemoteMftDirectory => LoadingKind::LocalMftDirectory,
            other => other,
        };
        self.0.set_progress(progress);
    }
    fn set_total(&self, total: u64) {
        self.0.set_total(total);
    }
    fn advance(&self, count: u64) {
        self.0.advance(count);
    }
    fn finish(&self) {
        self.0.finish();
    }
}

impl crate::loading::SnapshotSource for LocalDirectMftSource {
    fn load(
        &mut self,
        progress: &dyn crate::loading::LoadingReporter,
        _publish: &mut dyn FnMut(crate::snapshot::Snapshot) -> std::ops::ControlFlow<()>,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_with_preview(progress, None)
    }

    fn load_with_invalidation(
        &mut self,
        progress: &dyn crate::loading::LoadingReporter,
        publish: &mut dyn FnMut(Option<crate::snapshot::Snapshot>) -> std::ops::ControlFlow<()>,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let mut cleared = false;
        let result = {
            let mut forward = |snapshot: Option<crate::snapshot::Snapshot>| {
                cleared = snapshot.is_none();
                publish(snapshot)
            };
            self.load_with_preview(progress, Some(&mut forward))
        };
        if result.is_err() && !cleared {
            let _ = publish(None);
        }
        result
    }
}

impl LocalDirectMftSource {
    /// Read a socket-free direct view, clearing provisional frames whenever
    /// an attempt is invalidated before retrying it.
    fn load_with_preview(
        &mut self,
        progress: &dyn crate::loading::LoadingReporter,
        mut preview: Option<
            &mut dyn FnMut(Option<crate::snapshot::Snapshot>) -> std::ops::ControlFlow<()>,
        >,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        if progress.is_cancelled() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "local MFT read cancelled").into(),
            );
        }
        let mut direct = LocalDirectMft::open(&self.root)
            .map_err(|error| format!("cannot open local MFT for {:?}: {error}", self.root))?;
        if progress.is_cancelled() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "local MFT read cancelled").into(),
            );
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let reporter = LocalProgress(progress);
        let client = direct.client();
        let result = runtime.block_on(cancel_on_request(&reporter, async {
            match preview.as_deref_mut() {
                Some(preview) => {
                    super::direct_snapshot::load_existing_with_preview(
                        &client,
                        direct.root(),
                        &reporter,
                        preview,
                    )
                    .await
                }
                None => {
                    super::direct_snapshot::load_existing(&client, direct.root(), &reporter).await
                }
            }
        }));
        result.map_err(|error| {
            if matches!(error, super::Error::Cancelled) {
                return io::Error::new(io::ErrorKind::Interrupted, "local MFT read cancelled").into();
            }
            let reason = direct.failure().unwrap_or_else(|| error.to_string());
            format!("cannot read local MFT for {:?}: {reason}. If raw volume access requires elevated privileges, use --server HOST --indexed with an elevated service", self.root).into()
        })
    }
}

async fn wait_for_cancel(progress: &dyn crate::loading::LoadingReporter) {
    while !progress.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

async fn cancel_on_request<T>(
    progress: &dyn crate::loading::LoadingReporter,
    future: impl std::future::Future<Output = Result<T, super::Error>>,
) -> Result<T, super::Error> {
    tokio::select! {
        biased;
        _ = wait_for_cancel(progress) => Err(super::Error::Cancelled),
        result = future => result,
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct ReadOnly;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Refresh for ReadOnly {
    fn roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Busy
    }
}

/// Owns an MFT source and a socket-free client. The private temporary index
/// contains no file observations; it exists only to host the shared API's
/// read-only bookkeeping and is pinned until the last client releases it.
pub struct LocalDirectMft {
    api: Api,
    candidate: DirectCandidate,
    root: PathBuf,
    stage_directory: PathBuf,
}

impl LocalDirectMft {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn open(root: &Path) -> io::Result<Self> {
        let directory = Arc::new(PreviewDirectory::create(None)?);
        let stage_directory = directory.path().to_owned();
        let database = directory.path().join("local-api.sqlite3");
        drop(Index::open(&database).map_err(io::Error::other)?);
        let owner: Arc<dyn Send + Sync> = directory;
        let index = Index::open_existing_pinned_with_owner(&database, Some(owner))
            .map_err(io::Error::other)?;
        let api = Api::new(index, Arc::new(ReadOnly)).map_err(io::Error::other)?;
        let candidate = DirectCandidate::observed(
            root.to_owned(),
            1_000_000,
            8,
            1_000_000,
            Duration::from_secs(1),
        )?;
        let root = candidate.root().to_owned();
        let sender = candidate
            .sender()
            .ok_or_else(|| io::Error::other("direct MFT worker unavailable"))?;
        api.attach_direct(root.clone(), sender)?;
        Ok(Self {
            api,
            candidate,
            root,
            stage_directory,
        })
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    pub fn open(_: &Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "direct MFT is unavailable on this platform",
        ))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn client(&self) -> Client {
        Client::in_process(self.api.clone())
            .with_direct_stage_directory(self.stage_directory.clone())
    }

    /// The worker's actual startup failure, when it has already exited.
    pub fn failure(&mut self) -> Option<String> {
        match self.candidate.state() {
            super::direct_supervisor::DirectCandidateState::Failed { message } => Some(message),
            _ => None,
        }
    }
}

impl Drop for LocalDirectMft {
    fn drop(&mut self) {
        let _ = self.api.detach_direct(&self.root);
        self.api.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn cancelled_local_direct_source_clears_preview_before_opening_volume() {
        use crate::loading::SnapshotSource;
        let temporary = tempfile::tempdir().unwrap();
        let cancelled = Arc::new(AtomicBool::new(true));
        let tracker = crate::loading::LoadingTracker::with_cancellation(
            crate::loading::LoadingKind::LocalMftRoot,
            cancelled,
        );
        let mut source = LocalDirectMftSource {
            root: temporary.path().to_owned(),
        };
        let mut cleared = false;
        let error = source
            .load_with_invalidation(&tracker, &mut |snapshot| {
                cleared |= snapshot.is_none();
                std::ops::ControlFlow::Continue(())
            })
            .unwrap_err();
        assert!(cleared);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[tokio::test]
    async fn cancellation_drops_the_in_flight_local_direct_read() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let tracker = crate::loading::LoadingTracker::with_cancellation(
            crate::loading::LoadingKind::LocalMftRoot,
            cancelled.clone(),
        );
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().to_owned();
        let (started, ready) = tokio::sync::oneshot::channel();
        let trigger = tokio::spawn(async move {
            ready.await.unwrap();
            cancelled.store(true, Ordering::Release);
        });
        let result = cancel_on_request(&tracker, async move {
            let _owner = temporary;
            let _ = started.send(());
            std::future::pending::<Result<(), super::super::Error>>().await
        })
        .await;
        trigger.await.unwrap();
        assert!(matches!(result, Err(super::super::Error::Cancelled)));
        assert!(
            !path.exists(),
            "cancelled read retained its temporary owner"
        );
    }
}
