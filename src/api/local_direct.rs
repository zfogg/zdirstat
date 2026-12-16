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
        self.load_with_preview(progress, Some(publish))
    }
}

impl LocalDirectMftSource {
    /// Read a socket-free direct view, clearing provisional frames whenever
    /// an attempt is invalidated before retrying it.
    pub fn load_with_preview(
        &mut self,
        progress: &dyn crate::loading::LoadingReporter,
        preview: Option<
            &mut dyn FnMut(Option<crate::snapshot::Snapshot>) -> std::ops::ControlFlow<()>,
        >,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let mut direct = LocalDirectMft::open(&self.root)
            .map_err(|error| format!("cannot open local MFT for {:?}: {error}", self.root))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let reporter = LocalProgress(progress);
        let client = direct.client();
        let result = match preview {
            Some(preview) => runtime.block_on(super::direct_snapshot::load_existing_with_preview(
                &client,
                direct.root(),
                &reporter,
                preview,
            )),
            None => runtime.block_on(super::direct_snapshot::load_existing(
                &client,
                direct.root(),
                &reporter,
            )),
        };
        result.map_err(|error| {
            let reason = direct.failure().unwrap_or_else(|| error.to_string());
            format!("cannot read local MFT for {:?}: {reason}. If raw volume access requires elevated privileges, use --server HOST --indexed with an elevated service", self.root).into()
        })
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
