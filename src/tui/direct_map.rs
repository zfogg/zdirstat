//! Bounded directory replays for the provisional direct-MFT map.
use std::{
    future::Future,
    io,
    path::Path,
    time::{Duration, SystemTime},
};

use crate::{
    api::{self, direct_traversal_stage::DirectoryPass},
    index::{self, IndexedEntry},
    loading::{LoadingKind, LoadingProgress, LoadingReporter},
    map::{
        LayoutRect, LayoutRequest, MapDirectorySource, PagedTreeLayout, SourceDirectory,
        StagedTreeLimits, Treemap,
    },
    snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryKind},
};

use super::direct_totals::DirectReadTotals;

fn index_error(error: api::Error) -> index::Error {
    let kind = match &error {
        api::Error::Cancelled => io::ErrorKind::Interrupted,
        api::Error::Transport(error) => error.kind(),
        _ => io::ErrorKind::Other,
    };
    index::Error::Scan(io::Error::new(kind, error))
}

/// A replay is complete only if it visits every page and verifies the source
/// generation before and after the read. Implementations must run off the UI thread.
trait DirectoryReplay {
    fn visit(
        &self,
        handle: &api::DirectDirectoryHandle,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error>;
}

struct ClientReplay<'a> {
    client: &'a api::Client,
    runtime: &'a tokio::runtime::Runtime,
}

async fn cancellable<T>(
    cancel: &dyn Fn() -> bool,
    future: impl Future<Output = Result<T, api::Error>>,
) -> Result<T, api::Error> {
    tokio::pin!(future);
    loop {
        if cancel() {
            return Err(api::Error::Cancelled);
        }
        tokio::select! {
            result = &mut future => {
                if cancel() { return Err(api::Error::Cancelled); }
                return result;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

impl DirectoryReplay for ClientReplay<'_> {
    fn visit(
        &self,
        handle: &api::DirectDirectoryHandle,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(index::Error::Invalid(
                "direct map replay must run outside an async runtime",
            ));
        }
        self.runtime.block_on(async {
            cancellable(
                cancel,
                self.client
                    .verify_direct_mft_root(&handle.root, &handle.instance),
            )
            .await
            .map_err(index_error)?;
            let mut pager = api::DirectDirectoryPager::new(
                handle.root.clone(),
                Some(directory.entry.id),
                Some(handle.instance.clone()),
                256,
            )
            .map_err(index_error)?;
            while let Some(page) = cancellable(cancel, pager.next_page(self.client))
                .await
                .map_err(index_error)?
            {
                for entry in page.entries {
                    if cancel() {
                        return Err(index_error(api::Error::Cancelled));
                    }
                    visit(entry)?;
                }
            }
            cancellable(
                cancel,
                self.client
                    .verify_direct_mft_root(&handle.root, &handle.instance),
            )
            .await
            .map_err(index_error)?;
            Ok(())
        })
    }
}

struct DirectMapSource<'a, R> {
    totals: &'a DirectReadTotals,
    handle: api::DirectDirectoryHandle,
    generation: (u64, u64),
    replay: R,
}

impl<'a> DirectMapSource<'a, ClientReplay<'a>> {
    fn new(
        totals: &'a DirectReadTotals,
        handle: api::DirectDirectoryHandle,
        client: &'a api::Client,
        runtime: &'a tokio::runtime::Runtime,
    ) -> Result<Self, api::Error> {
        let generation = totals.settled_generation()?;
        totals.stage_for_generation(&handle, generation)?;
        Ok(Self {
            totals,
            handle,
            generation,
            replay: ClientReplay { client, runtime },
        })
    }
}

impl<R: DirectoryReplay> MapDirectorySource for DirectMapSource<'_, R> {
    fn visit_children(
        &self,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error> {
        if directory.entry.kind != EntryKind::Directory {
            return Err(index::Error::Invalid(
                "direct map source requires a directory",
            ));
        }
        let projected = self
            .totals
            .project_settled_entry(directory, self.generation, cancel)
            .map_err(index_error)?;
        if projected != *directory {
            return Err(index_error(api::Error::DirectResnapshot));
        }
        let stage = self
            .totals
            .stage_for_generation(&self.handle, self.generation)
            .map_err(index_error)?;
        let mut pass =
            DirectoryPass::begin(stage, directory.entry.id, directory.entry.path.clone())
                .map_err(index_error)?;
        self.replay
            .visit(&self.handle, directory, cancel, &mut |raw| {
                pass.record(&raw.entry, cancel).map_err(index_error)?;
                let entry = self
                    .totals
                    .project_settled_entry(&raw, self.generation, cancel)
                    .map_err(index_error)?;
                visit(entry)
            })?;
        pass.finish(cancel).map_err(index_error)?;
        self.totals
            .stage_for_generation(&self.handle, self.generation)
            .map_err(index_error)?;
        Ok(())
    }
}

/// Limits and geometry for a direct-MFT map.
pub struct DirectMapOptions {
    pub metric: ByteMetric,
    pub bounds: LayoutRect,
    pub limits: StagedTreeLimits,
}

struct MapProgress<'a> {
    reporter: &'a dyn LoadingReporter,
    local: bool,
}
impl LoadingReporter for MapProgress<'_> {
    fn is_cancelled(&self) -> bool {
        self.reporter.is_cancelled()
    }
    fn set_progress(&self, mut progress: LoadingProgress) {
        if self.local {
            progress.kind = match progress.kind {
                LoadingKind::RemoteMftRoot => LoadingKind::LocalMftRoot,
                LoadingKind::RemoteMftDirectory => LoadingKind::LocalMftDirectory,
                other => other,
            };
        }
        self.reporter.set_progress(progress);
    }
    fn set_total(&self, total: u64) {
        self.reporter.set_total(total);
    }
    fn advance(&self, count: u64) {
        self.reporter.advance(count);
    }
    // Traversal finishing does not mean layout has finished.
    fn finish(&self) {}
}

/// Build a provisional map from direct MFT pages without a full snapshot.
/// Remote clients use an anonymous, 256 MiB bounded SQLite staging database.
/// This must run outside a Tokio runtime and does not assert live-volume continuity.
pub fn layout_direct_existing(
    client: &api::Client,
    requested: &Path,
    treemap: &Treemap,
    options: DirectMapOptions,
    progress: &dyn LoadingReporter,
) -> Result<PagedTreeLayout, Box<dyn std::error::Error + Send + Sync>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("direct map must run outside an async runtime".into());
    }
    let local = client.direct_stage_directory().is_some();
    let reporter = MapProgress {
        reporter: progress,
        local,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let handle = runtime.block_on(api::direct_snapshot::wait_for_directory(
        || client.resolve_direct_mft_directory(requested, 1_000_000),
        &reporter,
    ))?;
    let totals = DirectReadTotals::with_hardlink_settlement(&handle);
    runtime
        .block_on(api::direct_snapshot::visit_existing_observed(
            client, requested, &reporter, &totals,
        ))
        .map_err(|error| match error {
            api::Error::Transport(ref source)
                if !local && source.kind() == io::ErrorKind::StorageFull =>
            {
                api::Error::Protocol(
                    "remote direct MFT staging exceeded its 256 MiB database limit".into(),
                )
            }
            other => other,
        })?;
    let generation = totals.settled_generation()?;
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    let raw_root = IndexedEntry {
        entry: Entry {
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
        },
        links: None,
        direct_coverage: Coverage::Partial,
        newest_file_mtime: None,
        earliest_file_birth: None,
    };
    let cancel = || progress.is_cancelled();
    let root = totals.project_settled_entry(&raw_root, generation, &cancel)?;
    let source = DirectMapSource::new(&totals, handle.clone(), client, &runtime)?;
    let layout = treemap
        .layout_source_tree(
            SourceDirectory {
                directory: root,
                reference_at: SystemTime::now(),
                source: &source,
                max_children: options.limits.max_children,
            },
            LayoutRequest {
                root: handle.id,
                metric: options.metric,
                bounds: options.bounds,
            },
            options.limits.max_retained,
            &cancel,
        )
        .map_err(|error| match error {
            index::Error::Scan(ref source)
                if !local && source.kind() == io::ErrorKind::StorageFull =>
            {
                index::Error::Invalid(
                    "remote direct MFT staging exceeded its 256 MiB database limit",
                )
            }
            other => other,
        })?;
    runtime.block_on(cancellable(
        &cancel,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    ))?;
    totals.stage_for_generation(&handle, generation)?;
    progress.finish();
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{
            direct_mft::{DirectContinuity, LinkIdentity, ObservedLink},
            direct_snapshot::DirectReadObserver,
        },
        map::{LayoutRect, LayoutRequest, SourceDirectory, Treemap},
        snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId},
    };
    use std::{
        cell::Cell,
        sync::{Arc, Mutex},
        time::SystemTime,
    };

    struct FakeReplay {
        items: Vec<IndexedEntry>,
        calls: Cell<usize>,
        omit_second: bool,
    }
    impl DirectoryReplay for FakeReplay {
        fn visit(
            &self,
            _: &api::DirectDirectoryHandle,
            _: &IndexedEntry,
            _: &dyn Fn() -> bool,
            visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
        ) -> Result<(), index::Error> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            for item in self.items.iter().take(if self.omit_second && call == 1 {
                0
            } else {
                self.items.len()
            }) {
                visit(item.clone())?;
            }
            Ok(())
        }
    }

    #[test]
    fn map_replays_settled_entries_and_rejects_changed_passes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            id: EntryId(1),
            instance: "0123456789abcdef0123456789abcdef".into(),
            continuity: DirectContinuity::Observed,
        };
        let file = ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "file".into(),
            },
            observation: crate::scan::Observation {
                path: root.join("file"),
                kind: EntryKind::File,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(10),
                    allocated: Bytes::Known(10),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed();
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let mut stage = crate::api::direct_traversal_stage::DirectTraversalStage::new(
            handle.id,
            &root,
            protected.path(),
        )
        .unwrap();
        stage
            .append(handle.id, std::slice::from_ref(&file), 0)
            .unwrap();
        totals.attach_stage(Arc::new(Mutex::new(stage))).unwrap();
        totals.page(std::slice::from_ref(&file)).unwrap();
        assert!(totals.finish_batch(256).unwrap());
        let generation = totals.settled_generation().unwrap();
        let unknown = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        let raw_root = IndexedEntry {
            entry: Entry {
                id: handle.id,
                parent: None,
                path: root,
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
            },
            links: None,
            direct_coverage: Coverage::Partial,
            newest_file_mtime: None,
            earliest_file_birth: None,
        };
        let root = totals
            .project_settled_entry(&raw_root, generation, &|| false)
            .unwrap();
        let source = DirectMapSource {
            totals: &totals,
            handle: handle.clone(),
            generation,
            replay: FakeReplay {
                items: vec![file.clone()],
                calls: Cell::new(0),
                omit_second: false,
            },
        };
        let request = LayoutRequest {
            root: handle.id,
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 40.0,
                bottom: 20.0,
            },
        };
        let layout = Treemap::with_minimum_footprint(1, 1)
            .one_level()
            .layout_source_directory(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: 10,
                },
                request,
                10,
                &|| false,
            )
            .unwrap();
        assert!(!layout.layout.tiles.is_empty());
        assert_eq!(source.replay.calls.get(), 2);
        let tree = Treemap::with_minimum_footprint(1, 1)
            .layout_source_tree(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: 10,
                },
                request,
                10,
                &|| false,
            )
            .unwrap();
        assert!(tree.entries.contains_key(&EntryId(2)));
        assert_eq!(tree.unknown_count, None);
        let changed = DirectMapSource {
            totals: &totals,
            handle,
            generation,
            replay: FakeReplay {
                items: vec![file],
                calls: Cell::new(0),
                omit_second: true,
            },
        };
        assert!(
            Treemap::with_minimum_footprint(1, 1)
                .one_level()
                .layout_source_directory(
                    SourceDirectory {
                        directory: root.clone(),
                        reference_at: SystemTime::now(),
                        source: &changed,
                        max_children: 10
                    },
                    request,
                    10,
                    &|| false
                )
                .is_err()
        );
        totals.invalidate();
        assert!(
            source
                .visit_children(&root, &|| false, &mut |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn local_direct_map_reads_pages_without_requesting_a_refresh() {
        use crate::api::direct_mft::{DirectQuery, DirectoryProgress, QueryPage};
        use std::{
            ops::ControlFlow,
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct NoRefresh;
        impl api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                panic!("unexpected refresh")
            }
        }
        struct Query {
            item: IndexedEntry,
            valid: Arc<AtomicBool>,
            pages: Arc<AtomicUsize>,
        }
        impl DirectQuery for Query {
            fn verify(&self) -> io::Result<()> {
                if self.valid.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(io::Error::other("generation invalidated"))
                }
            }
            fn page(
                &mut self,
                id: u64,
                cursor: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                assert_eq!(id, 1);
                assert!(cursor.is_none());
                self.pages.fetch_add(1, Ordering::AcqRel);
                Ok(QueryPage {
                    entries: vec![self.item.clone()],
                    next: None,
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                panic!("unexpected scan")
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::ErrorKind::NotFound.into())
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let item = ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "file".into(),
            },
            observation: crate::scan::Observation {
                path: root.join("file"),
                kind: EntryKind::File,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(10),
                    allocated: Bytes::Known(10),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed();
        let valid = Arc::new(AtomicBool::new(true));
        let pages = Arc::new(AtomicUsize::new(0));
        let (sender, worker) = api::direct_mft::spawn_direct_worker(4, {
            let valid = valid.clone();
            let pages = pages.clone();
            move |requests| {
                api::direct_mft::serve_direct_requests(&mut Query { item, valid, pages }, requests);
                Ok(())
            }
        })
        .unwrap();
        sender.mark_test_observed();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());
        let tracker = crate::loading::LoadingTracker::new(LoadingKind::LocalMftRoot);
        let make_options = || DirectMapOptions {
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 40.0,
                bottom: 20.0,
            },
            limits: StagedTreeLimits {
                max_children: 10,
                max_retained: 10,
            },
        };
        let layout = layout_direct_existing(
            &client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            make_options(),
            &tracker,
        )
        .unwrap();
        assert_eq!(
            layout.entries[&EntryId(2)].entry.subtree_bytes.apparent,
            Bytes::Partial(10)
        );
        assert_eq!(
            layout.entries[&EntryId(1)].entry.coverage,
            Coverage::Partial
        );
        assert_eq!(layout.unknown_count, None);
        assert!(pages.load(Ordering::Acquire) >= 3);
        let remote_client = api::Client::in_process(api.clone());
        let remote_tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteMftRoot);
        let remote = layout_direct_existing(
            &remote_client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            make_options(),
            &remote_tracker,
        )
        .unwrap();
        assert_eq!(
            remote.entries[&EntryId(2)].entry.subtree_bytes.apparent,
            Bytes::Partial(10)
        );
        let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let server_api = api.clone();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let listener = api::ListenerConfig {
                    port: 0,
                    ..Default::default()
                }
                .bind(server_api)
                .await
                .unwrap();
                let address = *listener
                    .addresses()
                    .iter()
                    .find(|address| address.is_ipv4())
                    .unwrap();
                address_tx.send(address).unwrap();
                listener
                    .serve(async {
                        let _ = shutdown.await;
                    })
                    .await
                    .unwrap();
            });
        });
        let address = address_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let network_client = api::Client::new(&format!("http://{address}"), None, None).unwrap();
        let network_tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteMftRoot);
        let network = layout_direct_existing(
            &network_client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            make_options(),
            &network_tracker,
        )
        .unwrap();
        assert_eq!(
            network.entries[&EntryId(2)].entry.subtree_bytes.apparent,
            Bytes::Partial(10)
        );
        valid.store(false, Ordering::Release);
        assert!(
            layout_direct_existing(
                &client,
                &root,
                &Treemap::with_minimum_footprint(1, 1),
                make_options(),
                &tracker
            )
            .is_err()
        );
        api.detach_direct(&root).unwrap();
        let _ = stop.send(());
        server.join().unwrap();
        worker.join().unwrap().unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a read-only NTFS image with sample/hello.txt and sample/sub/hardlink.txt"]
    fn local_direct_map_reads_real_ntfs_image_without_a_snapshot() {
        use crate::api::direct_mft::{
            self, Checkpoint, DirectoryNode, Guarded, MemoryFrontier, QuerySession, Raw,
            VerifiedObservation, WithMetadata,
        };
        use crate::scan::ntfs_index::DirectoryIndex;
        use std::{num::NonZeroUsize, ops::ControlFlow};
        struct NoRefresh;
        impl api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                panic!("unexpected refresh")
            }
        }
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let worker_root = root.clone();
        let (sender, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            let volume = ntfs_mft::Volume::from_fixture_image(&image).map_err(io::Error::other)?;
            let mft = volume.raw_mft().map_err(io::Error::other)?;
            let mut index = DirectoryIndex::new(
                mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?,
            )?;
            let volume_root = index.root_reference()?;
            let mut sample = None;
            index.visit_children(
                volume_root,
                || false,
                |child| {
                    if child.directory
                        && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                    {
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )?;
            let reference = sample.ok_or_else(|| io::Error::other("sample directory missing"))?;
            let metadata = VerifiedObservation::new(&mft, index, mft.volume_serial(), || Ok(()))?;
            let checkpoint = Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 1,
                generation: 1,
                continuity: DirectContinuity::Observed,
            };
            let guarded = Guarded::new(
                Raw(&mft),
                || Ok(checkpoint.clone()),
                |_, path: &Path| {
                    if path.starts_with(&worker_root) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                },
            );
            let source = WithMetadata::new(
                guarded,
                |parent: &Path, link: &direct_mft::LinkIdentity| metadata.read(parent, link),
                |_, path: &Path| {
                    if path.starts_with(&worker_root) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                },
            );
            let mut query = QuerySession::new(
                source,
                DirectoryNode {
                    reference,
                    id: 1,
                    path: worker_root.clone(),
                },
                MemoryFrontier::new(128)?,
                128,
            )?;
            direct_mft::serve_direct_requests(&mut query, requests);
            Ok(())
        })
        .unwrap();
        sender.mark_test_observed();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());
        let tracker = crate::loading::LoadingTracker::new(LoadingKind::LocalMftRoot);
        let layout = layout_direct_existing(
            &client,
            &root,
            &Treemap::with_minimum_footprint(1, 1),
            DirectMapOptions {
                metric: ByteMetric::Apparent,
                bounds: LayoutRect {
                    left: 0.0,
                    top: 0.0,
                    right: 80.0,
                    bottom: 40.0,
                },
                limits: StagedTreeLimits {
                    max_children: 100,
                    max_retained: 100,
                },
            },
            &tracker,
        )
        .unwrap();
        let root_entry = &layout.entries[&EntryId(1)].entry;
        assert_eq!(root_entry.descendants.files, 2);
        assert_eq!(root_entry.subtree_bytes.apparent, Bytes::Partial(5));
        assert_eq!(root_entry.coverage, Coverage::Partial);
        assert!(
            layout
                .entries
                .values()
                .any(|entry| entry.entry.path.ends_with("hello.txt"))
        );
        let metrics = crate::map::TerminalMetrics::default();
        let clip = crate::map::CellRect {
            left: 0,
            top: 0,
            right: 80,
            bottom: 20,
        };
        let frame = crate::map::TerminalFrame::quantize(
            &layout.layout,
            metrics,
            crate::map::TerminalViewport::new(clip),
        );
        let text = crate::map::TerminalText {
            glyphs: crate::map::Glyphs::Ascii,
        }
        .render(&layout, &layout.layout, &frame, clip, ByteMetric::Apparent);
        assert!(text.contains("hello.txt"), "{text}");
        assert!(text.contains("Coverage: partial"), "{text}");
        assert!(
            text.contains("Unknown apparent bytes: count unavailable"),
            "{text}"
        );
        api.detach_direct(&root).unwrap();
        worker.join().unwrap().unwrap();
    }
}
