//! Full, bounded provisional text snapshots from direct-MFT directory pages.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    time::{Duration, SystemTime},
};

use super::{Client, DirectDirectoryPager, Error, direct_live::DirectLiveEvent};
use crate::{
    loading::{LoadingKind, LoadingProgress, LoadingReporter},
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, Snapshot,
        SnapshotTimes,
    },
};
use futures_util::{Stream, StreamExt};

const MAX_ENTRIES: usize = 1_000_000;
const MAX_PATH_BYTES: usize = 256 * 1024 * 1024;

struct StreamTask(tokio::task::JoinHandle<Result<(), Error>>);
impl Drop for StreamTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Discovery can finish before the directory pages have all been read. Keep
// the subscription alive until then so an invalidated generation interrupts a
// pending page request. Older servers close normally after Finished; in that
// case the final root verification remains the compatibility fence.
async fn monitor_direct_events<S>(events: S) -> Result<(), Error>
where
    S: Stream<Item = Result<DirectLiveEvent, Error>>,
{
    futures_util::pin_mut!(events);
    let mut finished = false;
    while let Some(event) = events.next().await {
        match event {
            Ok(DirectLiveEvent::Finished { .. }) => finished = true,
            Ok(DirectLiveEvent::Invalidated { .. }) => return Err(Error::DirectResnapshot),
            Ok(DirectLiveEvent::Batch { .. }) => {}
            Err(Error::Disconnected) if finished => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    if finished {
        Ok(())
    } else {
        Err(Error::DirectResnapshot)
    }
}

/// Resolve the requested scope, subscribe before reading pages, and drain the
/// bounded stream concurrently. Directory pages are the initial snapshot;
/// stream gaps or an invalidated generation fail the entire operation.
pub async fn load(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
) -> Result<Snapshot, Error> {
    load_mode(client, requested, progress, true).await
}

/// Read direct MFT pages without starting or advancing the background scan.
pub async fn load_existing(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
) -> Result<Snapshot, Error> {
    load_mode(client, requested, progress, false).await
}

async fn wait_for_directory<F, Fut>(
    mut resolve: F,
    progress: &dyn LoadingReporter,
) -> Result<super::DirectDirectoryHandle, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<super::DirectDirectoryHandle>, Error>>,
{
    let handle = loop {
        match resolve().await {
            Ok(Some(handle)) => break handle,
            Ok(None) => return Err(Error::DirectUnavailable),
            Err(Error::DirectStarting { entries_inspected }) => {
                progress.set_progress(LoadingProgress {
                    kind: LoadingKind::RemoteMftRoot,
                    completed: entries_inspected,
                    total: None,
                });
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(error) => return Err(error),
        }
    };
    progress.set_progress(LoadingProgress {
        kind: LoadingKind::RemoteMftDirectory,
        completed: 0,
        total: None,
    });
    Ok(handle)
}

async fn load_mode(
    client: &Client,
    requested: &Path,
    progress: &dyn LoadingReporter,
    live: bool,
) -> Result<Snapshot, Error> {
    let handle = wait_for_directory(
        || client.resolve_direct_mft_directory(requested, 1_000_000),
        progress,
    )
    .await?;
    let mut stream = if live {
        let subscription = client
            .subscribe_direct_mft(&handle.root, &handle.instance)
            .await?;
        if subscription.continuity() != handle.continuity {
            return Err(Error::DirectResnapshot);
        }
        let events = futures_util::stream::unfold(subscription, |mut subscription| async move {
            let event = subscription.recv().await;
            Some((event, subscription))
        });
        Some(StreamTask(tokio::spawn(monitor_direct_events(events))))
    } else {
        None
    };
    let started = SystemTime::now();
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    let root = Entry {
        id: handle.id,
        parent: None,
        path: handle.path.clone(),
        kind: EntryKind::Directory,
        object: None,
        observed_bytes: unknown,
        subtree_bytes: unknown,
        descendants: Counts::default(),
        observed_at: None,
        modified_at: None,
        created_at: None,
        coverage: Coverage::Partial,
        stale: false,
    };
    let mut entries = vec![root];
    let mut ids = HashSet::from([handle.id]);
    let mut paths = HashSet::from([handle.path.clone()]);
    let mut path_bytes = handle.path.as_os_str().len().saturating_mul(8);
    let mut queue = VecDeque::from([(handle.id, handle.path.clone())]);
    while let Some((parent, directory)) = queue.pop_front() {
        let mut pager = DirectDirectoryPager::new(
            handle.root.clone(),
            Some(parent),
            Some(handle.instance.clone()),
            256,
        )?;
        loop {
            let page = pager.next_page(client);
            tokio::pin!(page);
            let page = loop {
                tokio::select! {
                    result = &mut page => break result?,
                    result = async { match &mut stream { Some(task) => Some((&mut task.0).await), None => std::future::pending().await } } => {
                        let Some(result) = result else { unreachable!() };
                        result.map_err(|error| Error::Protocol(format!("direct MFT stream task failed: {error}")))??;
                        stream = None;
                    }
                }
            };
            let Some(page) = page else { break };
            for indexed in page.entries {
                let entry = indexed.entry;
                if entry.parent != Some(parent)
                    || entry.path.parent() != Some(directory.as_path())
                    || !ids.insert(entry.id)
                    || !paths.insert(entry.path.clone())
                {
                    return Err(Error::DirectResnapshot);
                }
                path_bytes = path_bytes
                    .checked_add(entry.path.as_os_str().len().saturating_mul(8))
                    .ok_or_else(|| {
                        Error::Protocol("direct MFT snapshot path limit exceeded".into())
                    })?;
                if entries.len() >= MAX_ENTRIES || path_bytes > MAX_PATH_BYTES {
                    return Err(Error::Protocol(
                        "direct MFT snapshot exceeds its memory limits".into(),
                    ));
                }
                if entry.kind == EntryKind::Directory {
                    queue.push_back((entry.id, entry.path.clone()));
                }
                if entry.kind == EntryKind::File {
                    progress.advance(1);
                }
                entries.push(entry);
            }
        }
    }
    client
        .verify_direct_mft_root(&handle.root, &handle.instance)
        .await?;
    if let Some(task) = stream.as_mut()
        && task.0.is_finished()
    {
        (&mut task.0).await.map_err(|error| {
            Error::Protocol(format!("direct MFT stream task failed: {error}"))
        })??;
        stream = None;
    }
    let snapshot = materialize(handle.id, entries, started, handle.continuity)?;
    // Materializing a large tree can take time, too. Do not publish a view
    // whose generation was revoked while calculating its aggregates.
    client
        .verify_direct_mft_root(&handle.root, &handle.instance)
        .await?;
    if let Some(task) = stream.as_mut()
        && task.0.is_finished()
    {
        (&mut task.0).await.map_err(|error| {
            Error::Protocol(format!("direct MFT stream task failed: {error}"))
        })??;
    }
    progress.finish();
    Ok(snapshot)
}

fn materialize(
    root: EntryId,
    mut entries: Vec<Entry>,
    started: SystemTime,
    continuity: super::direct_mft::DirectContinuity,
) -> Result<Snapshot, Error> {
    let positions: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.id, index))
        .collect();
    let mut totals = vec![(None::<u64>, None::<u64>); entries.len()];
    for (index, entry) in entries.iter_mut().enumerate() {
        if entry.kind != EntryKind::Directory {
            totals[index] = (
                partial(entry.subtree_bytes.apparent)?,
                partial(entry.subtree_bytes.allocated)?,
            );
        } else {
            entry.descendants = Counts::default();
        }
    }
    for index in (0..entries.len()).rev() {
        let Some(parent) = entries[index].parent else {
            continue;
        };
        let parent_index = *positions.get(&parent).ok_or(Error::DirectResnapshot)?;
        if parent_index >= index || entries[parent_index].kind != EntryKind::Directory {
            return Err(Error::DirectResnapshot);
        }
        let child_counts = entries[index].descendants;
        let child_kind = entries[index].kind;
        let parent_counts = &mut entries[parent_index].descendants;
        parent_counts.files = parent_counts
            .files
            .checked_add(child_counts.files)
            .and_then(|v| v.checked_add(u64::from(child_kind == EntryKind::File)))
            .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?;
        parent_counts.directories = parent_counts
            .directories
            .checked_add(child_counts.directories)
            .and_then(|v| v.checked_add(u64::from(child_kind == EntryKind::Directory)))
            .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?;
        let child = totals[index];
        let (parent_apparent, parent_allocated) = &mut totals[parent_index];
        for (parent, value) in [(parent_apparent, child.0), (parent_allocated, child.1)] {
            if let Some(value) = value {
                *parent = Some(
                    parent
                        .unwrap_or(0)
                        .checked_add(value)
                        .ok_or_else(|| Error::Protocol("direct MFT byte total overflow".into()))?,
                );
            }
        }
    }
    for (entry, (apparent, allocated)) in entries.iter_mut().zip(totals) {
        if entry.kind == EntryKind::Directory {
            entry.coverage = Coverage::Partial;
            entry.subtree_bytes = ByteSizes {
                apparent: apparent.map_or(Bytes::Unknown, Bytes::Partial),
                allocated: allocated.map_or(Bytes::Unknown, Bytes::Partial),
            };
        }
    }
    let now = SystemTime::now();
    let issues = if continuity == super::direct_mft::DirectContinuity::Fenced {
        Vec::new()
    } else {
        vec![crate::snapshot::ScanIssue {
            path: entries.first().ok_or(Error::DirectResnapshot)?.path.clone(),
            kind: std::io::ErrorKind::Unsupported,
            message: "Direct MFT data is provisional; notifications can be delayed or missed"
                .into(),
        }]
    };
    Snapshot::new(
        root,
        entries,
        SnapshotTimes {
            started_at: started,
            finished_at: now,
            reference_at: now,
        },
        ByteAttribution::OncePerObject,
        issues,
    )
    .map_err(|error| Error::Protocol(format!("invalid direct MFT snapshot: {error}")))
}

fn partial(value: Bytes) -> Result<Option<u64>, Error> {
    match value {
        Bytes::Partial(value) => Ok(Some(value)),
        Bytes::Unknown => Ok(None),
        Bytes::Known(_) => Err(Error::DirectResnapshot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_loading_reports_startup_and_resets_for_directory_entries() {
        #[derive(Default)]
        struct Reporter(std::sync::Mutex<Vec<LoadingProgress>>);
        impl LoadingReporter for Reporter {
            fn set_progress(&self, progress: LoadingProgress) {
                self.0.lock().unwrap().push(progress);
            }
            fn advance(&self, _: u64) {}
            fn finish(&self) {}
        }
        let root = std::env::temp_dir().join("direct-loading");
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root,
            instance: "0123456789abcdef0123456789abcdef".into(),
            id: EntryId(1),
            continuity: super::super::direct_mft::DirectContinuity::Observed,
        };
        let mut attempts = 0;
        let reporter = Reporter::default();
        let ready = wait_for_directory(
            || {
                attempts += 1;
                std::future::ready(match attempts {
                    1 => Err(Error::DirectStarting {
                        entries_inspected: 7,
                    }),
                    2 => Err(Error::DirectStarting {
                        entries_inspected: 19,
                    }),
                    _ => Ok(Some(handle.clone())),
                })
            },
            &reporter,
        )
        .await
        .unwrap();
        assert_eq!(ready.id, handle.id);
        assert_eq!(
            *reporter.0.lock().unwrap(),
            vec![
                LoadingProgress {
                    kind: LoadingKind::RemoteMftRoot,
                    completed: 7,
                    total: None
                },
                LoadingProgress {
                    kind: LoadingKind::RemoteMftRoot,
                    completed: 19,
                    total: None
                },
                LoadingProgress {
                    kind: LoadingKind::RemoteMftDirectory,
                    completed: 0,
                    total: None
                },
            ]
        );
    }

    #[tokio::test]
    async fn direct_loading_preserves_startup_progress_on_failure() {
        use crate::loading::{LoadingSource, LoadingTracker};
        let tracker = LoadingTracker::new(LoadingKind::RemoteIndex);
        let mut attempts = 0;
        let result = wait_for_directory(
            || {
                attempts += 1;
                std::future::ready(if attempts == 1 {
                    Err(Error::DirectStarting {
                        entries_inspected: 7,
                    })
                } else {
                    Err(Error::DirectUnavailable)
                })
            },
            &tracker,
        )
        .await;
        assert!(matches!(result, Err(Error::DirectUnavailable)));
        assert_eq!(
            tracker.progress(),
            LoadingProgress {
                kind: LoadingKind::RemoteMftRoot,
                completed: 7,
                total: None,
            }
        );
    }

    #[tokio::test]
    async fn finished_discovery_keeps_monitoring_until_invalidation() {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let events = futures_util::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|event| (event, receiver))
        });
        let mut monitor = tokio::spawn(monitor_direct_events(events));
        sender
            .send(Ok(DirectLiveEvent::Finished { sequence: 0 }))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut monitor)
                .await
                .is_err()
        );
        sender.send(Err(Error::DirectResnapshot)).await.unwrap();
        assert!(matches!(
            monitor.await.unwrap(),
            Err(Error::DirectResnapshot)
        ));

        let legacy = futures_util::stream::iter([
            Ok(DirectLiveEvent::Finished { sequence: 0 }),
            Err(Error::Disconnected),
        ]);
        assert!(monitor_direct_events(legacy).await.is_ok());
        let premature = futures_util::stream::iter([Err(Error::Disconnected)]);
        assert!(matches!(
            monitor_direct_events(premature).await,
            Err(Error::Disconnected)
        ));
    }

    fn entry(id: u64, parent: Option<u64>, path: &Path, kind: EntryKind, size: Bytes) -> Entry {
        let bytes = ByteSizes {
            apparent: size,
            allocated: size,
        };
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: path.to_owned(),
            kind,
            object: None,
            observed_bytes: bytes,
            subtree_bytes: bytes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Partial,
            stale: false,
        }
    }

    #[test]
    fn bottom_up_totals_remain_partial_and_do_not_reuse_directory_counts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("dir");
        let mut child_dir = entry(2, Some(1), &dir, EntryKind::Directory, Bytes::Partial(99));
        child_dir.descendants.files = 99;
        let snapshot = materialize(
            EntryId(1),
            vec![
                entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
                child_dir,
                entry(
                    3,
                    Some(2),
                    &dir.join("a"),
                    EntryKind::File,
                    Bytes::Partial(7),
                ),
                entry(
                    4,
                    Some(2),
                    &dir.join("hardlink"),
                    EntryKind::File,
                    Bytes::Unknown,
                ),
            ],
            SystemTime::now(),
            super::super::direct_mft::DirectContinuity::Observed,
        )
        .unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(
            snapshot.root().descendants,
            Counts {
                files: 2,
                directories: 1
            }
        );
        assert_eq!(snapshot.entry(EntryId(2)).unwrap().descendants.files, 2);
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.issues().len(), 1);
    }

    #[test]
    fn rejects_out_of_order_parents_and_claimed_complete_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(
            materialize(
                EntryId(1),
                vec![
                    entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
                    entry(
                        3,
                        Some(2),
                        &root.join("d").join("f"),
                        EntryKind::File,
                        Bytes::Partial(1)
                    ),
                    entry(
                        2,
                        Some(1),
                        &root.join("d"),
                        EntryKind::Directory,
                        Bytes::Unknown
                    ),
                ],
                SystemTime::now(),
                super::super::direct_mft::DirectContinuity::Fenced,
            )
            .is_err()
        );
        assert!(
            materialize(
                EntryId(1),
                vec![
                    entry(1, None, root, EntryKind::Directory, Bytes::Unknown),
                    entry(
                        2,
                        Some(1),
                        &root.join("f"),
                        EntryKind::File,
                        Bytes::Known(1)
                    ),
                ],
                SystemTime::now(),
                super::super::direct_mft::DirectContinuity::Fenced,
            )
            .is_err()
        );
    }
}
