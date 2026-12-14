//! Snapshot-source adapter for a read-only indexed API.
use std::{
    future::Future,
    ops::ControlFlow,
    path::PathBuf,
    time::{Duration, SystemTime},
};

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

/// One bounded directory-page view. `snapshot` is absent for an empty pending
/// page so a renderer can retain its current map while the source makes progress.
pub struct DirectSnapshotPage {
    pub snapshot: Option<Snapshot>,
    pub has_more: bool,
}

/// Source of bounded partial snapshots without materializing a whole tree.
pub trait IncrementalDirectorySource {
    fn next_snapshot(
        &mut self,
    ) -> impl Future<Output = Result<Option<DirectSnapshotPage>, Error>> + '_;
}

/// Reads pages of one verified direct-MFT directory, throttling materialization
/// to two pages per second. Each snapshot represents only its page, never a
/// complete directory or a consistent live-volume snapshot.
pub struct DirectMftPageSource {
    client: Client,
    pager: super::DirectDirectoryPager,
    directory: PathBuf,
    directory_id: crate::snapshot::EntryId,
    next_materialize: Option<tokio::time::Instant>,
}

impl DirectMftPageSource {
    pub fn new(
        client: Client,
        handle: super::DirectDirectoryHandle,
        limit: u32,
    ) -> Result<Self, Error> {
        if !handle.path.is_absolute()
            || !handle.path.starts_with(&handle.root)
            || handle
                .path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(Error::Protocol("invalid direct MFT directory scope".into()));
        }
        let pager = super::DirectDirectoryPager::new(
            handle.root,
            Some(handle.id),
            Some(handle.instance),
            limit,
        )?;
        Ok(Self {
            client,
            pager,
            directory: handle.path,
            directory_id: handle.id,
            next_materialize: None,
        })
    }
}

impl IncrementalDirectorySource for DirectMftPageSource {
    async fn next_snapshot(&mut self) -> Result<Option<DirectSnapshotPage>, Error> {
        if self.pager.is_finished() {
            return Ok(None);
        }
        if let Some(deadline) = self.next_materialize {
            tokio::time::sleep_until(deadline).await;
        }
        let Some(page) = self.pager.next_page(&self.client).await? else {
            return Ok(None);
        };
        let has_more = page.next.is_some();
        let snapshot = if page.entries.is_empty() && has_more {
            None
        } else {
            Some(direct_page_snapshot(
                &self.directory,
                self.directory_id,
                page.entries,
            )?)
        };
        self.next_materialize = Some(tokio::time::Instant::now() + Duration::from_millis(500));
        Ok(Some(DirectSnapshotPage { snapshot, has_more }))
    }
}

fn direct_page_snapshot(
    directory: &std::path::Path,
    directory_id: crate::snapshot::EntryId,
    children: Vec<crate::index::IndexedEntry>,
) -> Result<Snapshot, Error> {
    use crate::snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryKind, SnapshotTimes,
    };
    let mut apparent = None::<u64>;
    let mut allocated = None::<u64>;
    let mut counts = Counts::default();
    for child in &children {
        let entry = &child.entry;
        if entry.parent != Some(directory_id)
            || entry.path.parent() != Some(directory)
            || entry.coverage == Coverage::Complete
            || child.direct_coverage == Coverage::Complete
            || entry.stale
        {
            return Err(Error::Protocol("invalid direct MFT directory page".into()));
        }
        match entry.kind {
            EntryKind::File => {
                counts.files = counts
                    .files
                    .checked_add(1)
                    .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?
            }
            EntryKind::Directory => {
                counts.directories = counts
                    .directories
                    .checked_add(1)
                    .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?
            }
            _ => {}
        }
        for (value, sum) in [
            (entry.subtree_bytes.apparent, &mut apparent),
            (entry.subtree_bytes.allocated, &mut allocated),
        ] {
            match value {
                Bytes::Known(_) => {
                    return Err(Error::Protocol(
                        "complete bytes in provisional MFT page".into(),
                    ));
                }
                Bytes::Partial(value) => {
                    *sum =
                        Some(sum.unwrap_or(0).checked_add(value).ok_or_else(|| {
                            Error::Protocol("direct MFT byte count overflow".into())
                        })?)
                }
                Bytes::Unknown => {}
            }
        }
    }
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    let root = Entry {
        id: directory_id,
        parent: None,
        path: directory.to_owned(),
        kind: EntryKind::Directory,
        object: None,
        observed_bytes: unknown,
        subtree_bytes: ByteSizes {
            apparent: apparent.map_or(Bytes::Unknown, Bytes::Partial),
            allocated: allocated.map_or(Bytes::Unknown, Bytes::Partial),
        },
        descendants: counts,
        observed_at: None,
        modified_at: None,
        created_at: None,
        coverage: Coverage::Partial,
        stale: false,
    };
    let now = SystemTime::now();
    Snapshot::new(
        directory_id,
        std::iter::once(root).chain(children.into_iter().map(|child| child.entry)),
        SnapshotTimes {
            started_at: now,
            finished_at: now,
            reference_at: now,
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .map_err(|error| Error::Protocol(format!("invalid direct MFT snapshot: {error}")))
}

#[cfg(test)]
mod direct_page_tests {
    use super::*;
    use crate::{
        api::direct_mft::{LinkIdentity, ObservedLink},
        scan::Observation,
        snapshot::{ByteSizes, Bytes, Coverage, EntryId, EntryKind},
    };

    fn child(directory: &std::path::Path) -> crate::index::IndexedEntry {
        ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "one".into(),
            },
            observation: Observation {
                path: directory.join("one"),
                kind: EntryKind::File,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(3),
                    allocated: Bytes::Known(4),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[test]
    fn snapshot_is_partial_and_rejects_wrong_parent_or_complete_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let mut item = child(directory.path());
        let snapshot =
            direct_page_snapshot(directory.path(), EntryId(1), vec![item.clone()]).unwrap();
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(3));
        assert_eq!(snapshot.root().descendants.files, 1);
        item.entry.path = directory.path().join("elsewhere").join("one");
        assert!(direct_page_snapshot(directory.path(), EntryId(1), vec![item]).is_err());
        let mut item = child(directory.path());
        item.entry.subtree_bytes.apparent = Bytes::Known(3);
        assert!(direct_page_snapshot(directory.path(), EntryId(1), vec![item]).is_err());
    }
}
