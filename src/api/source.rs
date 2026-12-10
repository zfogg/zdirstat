//! Snapshot-source adapter for a read-only indexed API.
use std::{ops::ControlFlow, path::PathBuf};

use super::{Client, Error};
use crate::{
    loading::{LoadingReporter, SnapshotSource},
    snapshot::{EntryKind, Snapshot},
};

/// Loads an existing committed remote snapshot without requesting a scan.
pub struct RemoteIndexSource {
    pub client: Client,
    pub requested: PathBuf,
    pub canonical: PathBuf,
}

impl SnapshotSource for RemoteIndexSource {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        _publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let response = runtime.block_on(async {
            match self.client.snapshot(&self.requested).await {
                Err(Error::Response { status, code, .. })
                    if self.canonical != self.requested
                        && (status == 404 || code == "invalid_request") =>
                {
                    self.client.snapshot(&self.canonical).await
                }
                result => result,
            }
        })?;
        let snapshot = response
            .snapshot
            .ok_or_else(|| format!("no committed index exists for {}", self.requested.display()))?
            .into_snapshot()?;
        for entry in snapshot.entries() {
            if entry.kind == EntryKind::File {
                progress.advance(1);
            }
        }
        progress.finish();
        Ok(snapshot)
    }
}
