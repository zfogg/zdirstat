//! Bounded tree builder for direct-MFT sources (both in-memory snapshots and
//! streamed fallback for volumes that exceed the direct snapshot limit).

use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    io,
    path::Path,
};

use crate::{
    api,
    index::{self, IndexedEntry},
    loading::{LoadingKind, LoadingProgress, LoadingReporter},
    map::MapDirectorySource,
    snapshot::{ByteMetric, Entry, EntryId, EntryKind},
    tree::{
        BoundedTree, SortedChildren, TreeDirectorySource, TreeError, TreeOptions, TreeSort,
        build_snapshot_tree, build_tree,
    },
};

use super::{
    FrameError,
    direct_map::{DirectMapSource, MapProgress, cancellable, index_error, provisional_root},
    direct_totals::DirectReadTotals,
};

struct WorstFirstIndexed {
    indexed: IndexedEntry,
    sort: TreeSort,
    metric: ByteMetric,
}

impl PartialEq for WorstFirstIndexed {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for WorstFirstIndexed {}

impl PartialOrd for WorstFirstIndexed {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirstIndexed {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort
            .compare_entries(&self.indexed.entry, &other.indexed.entry, self.metric)
    }
}

fn tree_error_from_index(error: index::Error, local: bool) -> TreeError {
    match error {
        index::Error::Scan(io_err) => {
            if !local && io_err.kind() == io::ErrorKind::StorageFull {
                return TreeError::Api(api::Error::Protocol(
                    "remote direct MFT staging exceeded its 256 MiB database limit".into(),
                ));
            }
            if io_err
                .get_ref()
                .is_some_and(|inner| inner.is::<api::Error>())
            {
                let api_err = io_err
                    .into_inner()
                    .expect("verified api::Error inner")
                    .downcast::<api::Error>()
                    .expect("verified api::Error downcast");
                return TreeError::Api(*api_err);
            }
            TreeError::Index(index::Error::Scan(io_err))
        }
        other => TreeError::Index(other),
    }
}

fn frame_error_from_tree(error: TreeError) -> FrameError {
    match error {
        TreeError::Api(api_err) => Box::new(api_err),
        TreeError::Index(index_err) => Box::new(index_err),
        TreeError::Io(io_err) => Box::new(io_err),
        other => Box::new(other),
    }
}

fn remote_stage_error(error: api::Error, local: bool) -> api::Error {
    match error {
        api::Error::Transport(ref source)
            if !local && source.kind() == io::ErrorKind::StorageFull =>
        {
            api::Error::Protocol(
                "remote direct MFT staging exceeded its 256 MiB database limit".into(),
            )
        }
        other => other,
    }
}

struct DirectTreeSource<'a, S> {
    source: &'a S,
    root: Entry,
    directories: HashMap<EntryId, IndexedEntry>,
    local: bool,
    cancel: &'a dyn Fn() -> bool,
}

impl<'a, S: MapDirectorySource> DirectTreeSource<'a, S> {
    fn new(source: &'a S, root: IndexedEntry, local: bool, cancel: &'a dyn Fn() -> bool) -> Self {
        let root_entry = root.entry.clone();
        let mut directories = HashMap::new();
        if root_entry.kind == EntryKind::Directory {
            directories.insert(root_entry.id, root);
        }
        Self {
            source,
            root: root_entry,
            directories,
            local,
            cancel,
        }
    }
}

impl<S: MapDirectorySource> TreeDirectorySource for DirectTreeSource<'_, S> {
    fn root(&self) -> &Entry {
        &self.root
    }

    fn discard_candidate(&mut self, id: EntryId) {
        self.directories.remove(&id);
    }

    fn children(
        &mut self,
        parent: EntryId,
        sort: TreeSort,
        metric: ByteMetric,
        limit: u32,
    ) -> Result<SortedChildren, TreeError> {
        if (self.cancel)() {
            return Err(TreeError::Api(api::Error::Cancelled));
        }
        let directory = self.directories.remove(&parent).ok_or_else(|| {
            TreeError::Message(format!(
                "direct MFT directory {parent:?} is missing from settled traversal state"
            ))
        })?;
        let capacity = limit as usize;
        let mut retained = BinaryHeap::<WorstFirstIndexed>::with_capacity(
            capacity.min(api::MAX_QUERY_PAGE as usize),
        );
        let mut total = 0u64;

        self.source
            .visit_children(&directory, self.cancel, &mut |child| {
                if (self.cancel)() {
                    return Err(index_error(api::Error::Cancelled));
                }
                total = total
                    .checked_add(1)
                    .ok_or(index::Error::Invalid("directory child count overflow"))?;
                if capacity == 0 {
                    return Ok(());
                }
                if retained.len() < capacity {
                    retained.push(WorstFirstIndexed {
                        indexed: child,
                        sort,
                        metric,
                    });
                } else if retained.peek().is_some_and(|worst| {
                    sort.compare_entries(&child.entry, &worst.indexed.entry, metric)
                        == Ordering::Less
                }) {
                    retained.pop();
                    retained.push(WorstFirstIndexed {
                        indexed: child,
                        sort,
                        metric,
                    });
                }
                Ok(())
            })
            .map_err(|error| tree_error_from_index(error, self.local))?;

        let mut kept: Vec<IndexedEntry> = retained.into_iter().map(|item| item.indexed).collect();
        kept.sort_unstable_by(|left, right| {
            sort.compare_entries(&left.entry, &right.entry, metric)
        });

        let mut entries = Vec::with_capacity(kept.len());
        for item in kept {
            if item.entry.kind == EntryKind::Directory {
                self.directories.insert(item.entry.id, item.clone());
            }
            entries.push(item.entry);
        }
        Ok(SortedChildren { entries, total })
    }
}

/// Build a bounded best-first tree from an existing direct-MFT client.
///
/// First attempts `api::direct::snapshot::load_existing` on a current-thread
/// Tokio runtime and builds the tree directly from the resulting `Snapshot`.
/// If the volume exceeds `api::Error::DirectSnapshotLimit`, falls back to
/// bounded streaming via `DirectReadTotals` + `visit_existing_observed` +
/// direct directory pages without materializing a full snapshot in memory.
///
/// Must run outside an async Tokio runtime.
pub fn build_direct_mft_tree(
    client: &api::Client,
    root: &Path,
    options: TreeOptions,
    progress: &dyn LoadingReporter,
) -> Result<BoundedTree, FrameError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("direct tree must run outside an async runtime".into());
    }
    if progress.is_cancelled() {
        return Err(Box::new(api::Error::Cancelled));
    }
    let local = client.direct_stage_directory().is_some();
    let reporter = MapProgress {
        reporter: progress,
        local,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    match runtime.block_on(api::direct::snapshot::load_existing(
        client, root, &reporter,
    )) {
        Ok(snapshot) => {
            if progress.is_cancelled() {
                return Err(Box::new(api::Error::Cancelled));
            }
            let tree = build_snapshot_tree(&snapshot, options).map_err(frame_error_from_tree)?;
            if progress.is_cancelled() {
                return Err(Box::new(api::Error::Cancelled));
            }
            progress.finish();
            Ok(tree)
        }
        Err(api::Error::DirectSnapshotLimit) => {
            if progress.is_cancelled() {
                return Err(Box::new(api::Error::Cancelled));
            }
            reporter.set_progress(LoadingProgress {
                kind: LoadingKind::RemoteMftDirectory,
                completed: 0,
                total: None,
            });
            build_direct_mft_tree_streamed_inner(
                client, root, options, progress, &reporter, local, &runtime,
            )
        }
        Err(error) => Err(Box::new(error)),
    }
}

/// Build a bounded best-first tree directly via the streamed MFT path,
/// skipping `api::direct::snapshot::load_existing` when the caller already
/// knows the volume exceeds `api::Error::DirectSnapshotLimit`.
///
/// Must run outside an async Tokio runtime.
pub fn build_direct_mft_tree_streamed(
    client: &api::Client,
    root: &Path,
    options: TreeOptions,
    progress: &dyn LoadingReporter,
) -> Result<BoundedTree, FrameError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("direct tree must run outside an async runtime".into());
    }
    if progress.is_cancelled() {
        return Err(Box::new(api::Error::Cancelled));
    }
    let local = client.direct_stage_directory().is_some();
    let reporter = MapProgress {
        reporter: progress,
        local,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    reporter.set_progress(LoadingProgress {
        kind: LoadingKind::RemoteMftDirectory,
        completed: 0,
        total: None,
    });
    build_direct_mft_tree_streamed_inner(
        client, root, options, progress, &reporter, local, &runtime,
    )
}

fn build_direct_mft_tree_streamed_inner(
    client: &api::Client,
    requested: &Path,
    options: TreeOptions,
    progress: &dyn LoadingReporter,
    reporter: &MapProgress<'_>,
    local: bool,
    runtime: &tokio::runtime::Runtime,
) -> Result<BoundedTree, FrameError> {
    let handle = runtime.block_on(api::direct::snapshot::wait_for_directory(
        || client.resolve_direct_mft_directory(requested, 1_000_000),
        reporter,
    ))?;
    let totals = DirectReadTotals::with_hardlink_settlement(&handle);
    runtime
        .block_on(api::direct::snapshot::visit_existing_observed(
            client, requested, reporter, &totals,
        ))
        .map_err(|error| remote_stage_error(error, local))?;
    let generation = totals.settled_generation()?;
    let raw_root = provisional_root(&handle);
    let cancel = || progress.is_cancelled();
    let root = totals.project_settled_entry(&raw_root, generation, &cancel)?;
    let map_source = DirectMapSource::new(&totals, handle.clone(), client, runtime)?;
    let mut tree_source = DirectTreeSource::new(&map_source, root, local, &cancel);
    let tree = build_tree(&mut tree_source, options).map_err(frame_error_from_tree)?;
    runtime.block_on(cancellable(
        &cancel,
        client.verify_direct_mft_root(&handle.root, &handle.instance),
    ))?;
    totals.stage_for_generation(&handle, generation)?;
    if progress.is_cancelled() {
        return Err(Box::new(api::Error::Cancelled));
    }
    progress.finish();
    Ok(tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        ops::ControlFlow,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use crate::{
        api::direct::{
            mft::{
                DirectContinuity, DirectQuery, DirectoryProgress, LinkIdentity, ObservedLink,
                QueryPage, serve_direct_requests, spawn_direct_worker,
            },
            snapshot::DirectReadObserver,
            traversal_stage::DirectTraversalStage,
        },
        loading::LoadingTracker,
        snapshot::{ByteSizes, Bytes, ObjectId},
        tree::TreeLineKind,
    };

    use super::super::direct_map::DirectoryReplay;

    const ALL_SORTS: [TreeSort; 7] = [
        TreeSort::Size,
        TreeSort::SizeAscending,
        TreeSort::Name,
        TreeSort::Modified,
        TreeSort::ModifiedAscending,
        TreeSort::Created,
        TreeSort::CreatedAscending,
    ];

    struct NoRefresh;
    impl api::Refresh for NoRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn request(&self, _: &Path) -> api::RefreshReply {
            panic!("unexpected refresh")
        }
    }

    fn ts(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_link(
        id: u64,
        parent: u64,
        path: PathBuf,
        kind: EntryKind,
        object: Option<u128>,
        links: Option<u64>,
        bytes: ByteSizes,
        modified_at: Option<SystemTime>,
        created_at: Option<SystemTime>,
    ) -> IndexedEntry {
        ObservedLink {
            id,
            parent_id: parent,
            link: LinkIdentity {
                parent,
                reference: id,
                name: path
                    .file_name()
                    .expect("non-root entry needs file name")
                    .to_owned(),
            },
            observation: crate::scan::Observation {
                path,
                kind,
                object: object.map(|file| ObjectId { volume: 1, file }),
                links,
                bytes,
                observed_at: ts(1000),
                modified_at,
                created_at,
            },
        }
        .into_provisional_indexed()
    }

    fn known(apparent: u64, allocated: u64) -> ByteSizes {
        ByteSizes {
            apparent: Bytes::Known(apparent),
            allocated: Bytes::Known(allocated),
        }
    }

    struct TreeQuery {
        children: HashMap<u64, Vec<IndexedEntry>>,
        valid: Arc<AtomicBool>,
        page_size: usize,
        cancel_after_pages: Option<(usize, Arc<AtomicBool>)>,
        pages_served: usize,
    }

    impl DirectQuery for TreeQuery {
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
            limit: usize,
            _: usize,
            _: &mut dyn FnMut() -> ControlFlow<()>,
        ) -> io::Result<QueryPage> {
            self.pages_served += 1;
            if let Some((threshold, cancel_flag)) = &self.cancel_after_pages
                && self.pages_served >= *threshold
            {
                cancel_flag.store(true, Ordering::Release);
            }
            let all = self.children.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            let start = cursor.map_or(0, |c| {
                usize::from_str_radix(c, 16).expect("hex test cursor")
            });
            let take = limit.min(self.page_size.max(1));
            let end = (start + take).min(all.len());
            let entries = all[start..end].to_vec();
            let next = (end < all.len()).then(|| format!("{end:048x}"));
            Ok(QueryPage { entries, next })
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

    fn build_sample_direct_children(root: &Path) -> HashMap<u64, Vec<IndexedEntry>> {
        let dir_a = root.join("alpha");
        let dir_b = root.join("beta");
        let nested = dir_a.join("nested");

        let mut children: HashMap<u64, Vec<IndexedEntry>> = HashMap::new();
        children.insert(
            1,
            vec![
                make_link(
                    2,
                    1,
                    dir_a.clone(),
                    EntryKind::Directory,
                    Some(2),
                    Some(1),
                    known(0, 0),
                    Some(ts(300)),
                    Some(ts(100)),
                ),
                make_link(
                    3,
                    1,
                    dir_b.clone(),
                    EntryKind::Directory,
                    Some(3),
                    Some(1),
                    known(0, 0),
                    Some(ts(200)),
                    Some(ts(50)),
                ),
                make_link(
                    4,
                    1,
                    root.join("loose.bin"),
                    EntryKind::File,
                    Some(4),
                    Some(1),
                    known(500, 400),
                    Some(ts(400)),
                    Some(ts(200)),
                ),
                make_link(
                    5,
                    1,
                    root.join("unknown.dat"),
                    EntryKind::File,
                    Some(5),
                    Some(1),
                    ByteSizes {
                        apparent: Bytes::Unknown,
                        allocated: Bytes::Unknown,
                    },
                    None,
                    None,
                ),
            ],
        );
        // Hard-linked file object 99 appears in both alpha/shared.bin (owner, lexically earlier)
        // and beta/shared.bin (alias, uncharged).
        children.insert(
            2,
            vec![
                make_link(
                    6,
                    2,
                    dir_a.join("shared.bin"),
                    EntryKind::File,
                    Some(99),
                    Some(2),
                    known(1_000, 1_024),
                    Some(ts(600)),
                    Some(ts(150)),
                ),
                make_link(
                    7,
                    2,
                    nested.clone(),
                    EntryKind::Directory,
                    Some(7),
                    Some(1),
                    known(0, 0),
                    Some(ts(500)),
                    Some(ts(120)),
                ),
                make_link(
                    8,
                    2,
                    dir_a.join("tiny.txt"),
                    EntryKind::File,
                    Some(8),
                    Some(1),
                    known(50, 64),
                    Some(ts(250)),
                    Some(ts(180)),
                ),
            ],
        );
        children.insert(
            3,
            vec![
                make_link(
                    9,
                    3,
                    dir_b.join("shared.bin"),
                    EntryKind::File,
                    Some(99),
                    Some(2),
                    known(1_000, 1_024),
                    Some(ts(600)),
                    Some(ts(150)),
                ),
                make_link(
                    10,
                    3,
                    dir_b.join("mid.bin"),
                    EntryKind::File,
                    Some(10),
                    Some(1),
                    known(700, 512),
                    Some(ts(350)),
                    Some(ts(90)),
                ),
            ],
        );
        children.insert(
            7,
            vec![
                make_link(
                    11,
                    7,
                    nested.join("deep.bin"),
                    EntryKind::File,
                    Some(11),
                    Some(1),
                    known(300, 256),
                    Some(ts(700)),
                    Some(ts(110)),
                ),
                make_link(
                    12,
                    7,
                    nested.join("leaf.txt"),
                    EntryKind::File,
                    Some(12),
                    Some(1),
                    known(10, 16),
                    Some(ts(100)),
                    Some(ts(80)),
                ),
            ],
        );
        children
    }

    fn setup_direct_api(
        root: &Path,
        children: HashMap<u64, Vec<IndexedEntry>>,
        valid: Arc<AtomicBool>,
        page_size: usize,
        cancel_after_pages: Option<(usize, Arc<AtomicBool>)>,
    ) -> (api::Api, std::thread::JoinHandle<io::Result<()>>) {
        let index = crate::index::Index::open(root.join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let (sender, worker) = spawn_direct_worker(4, move |requests| {
            serve_direct_requests(
                &mut TreeQuery {
                    children,
                    valid,
                    page_size,
                    cancel_after_pages,
                    pages_served: 0,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        sender.mark_test_observed();
        api.attach_direct(root.to_owned(), sender).unwrap();
        (api, worker)
    }

    #[test]
    fn snapshot_and_streamed_paths_match_across_sorts_metrics_and_hardlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let (api, worker) =
            setup_direct_api(&root, build_sample_direct_children(&root), valid, 2, None);

        let local_client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());
        let remote_client = api::Client::in_process(api.clone());
        for sort in ALL_SORTS {
            for metric in [ByteMetric::Allocated, ByteMetric::Apparent] {
                for summarize in [false, true] {
                    for (max_depth, limit) in [(3, 20), (2, 4), (1, 2), (0, 10), (3, 0)] {
                        let options = TreeOptions {
                            max_depth,
                            limit,
                            summarize,
                            sort,
                            metric,
                        };
                        let tracker_fast = LoadingTracker::new(LoadingKind::LocalMftRoot);
                        let fast_tree =
                            build_direct_mft_tree(&local_client, &root, options, &tracker_fast)
                                .unwrap();

                        let tracker_local_stream = LoadingTracker::new(LoadingKind::LocalMftRoot);
                        let streamed_local = build_direct_mft_tree_streamed(
                            &local_client,
                            &root,
                            options,
                            &tracker_local_stream,
                        )
                        .unwrap();

                        let tracker_remote_stream = LoadingTracker::new(LoadingKind::RemoteMftRoot);
                        let streamed_remote = build_direct_mft_tree_streamed(
                            &remote_client,
                            &root,
                            options,
                            &tracker_remote_stream,
                        )
                        .unwrap();

                        assert_eq!(
                            streamed_local, fast_tree,
                            "local streamed mismatch for sort={sort:?} metric={metric:?} summarize={summarize} depth={max_depth} limit={limit}"
                        );
                        assert_eq!(
                            streamed_remote, fast_tree,
                            "remote streamed mismatch for sort={sort:?} metric={metric:?} summarize={summarize} depth={max_depth} limit={limit}"
                        );
                    }
                }
            }
        }

        // Verify hard-link settlement specifically:
        // alpha gets shared.bin (1024) + deep.bin (256) + tiny.txt (64) + leaf.txt (16) = 1360 allocated.
        // beta gets only mid.bin (512); beta/shared.bin is the uncharged alias (Bytes::Unknown).
        // root gets 1360 + 512 + 400 (loose.bin) = 2272 allocated.
        let tracker = LoadingTracker::new(LoadingKind::LocalMftRoot);
        let full = build_direct_mft_tree(
            &local_client,
            &root,
            TreeOptions {
                max_depth: 4,
                limit: 50,
                summarize: false,
                sort: TreeSort::Size,
                metric: ByteMetric::Allocated,
            },
            &tracker,
        )
        .unwrap();
        assert_eq!(full.root.subtree_bytes.allocated, Bytes::Partial(2_272));
        assert_eq!(full.root.subtree_bytes.apparent, Bytes::Partial(2_560));

        let find_entry = |id: u64| {
            full.lines.iter().find_map(|line| match &line.kind {
                TreeLineKind::Entry { entry, .. } if entry.id == EntryId(id) => Some(entry),
                _ => None,
            })
        };
        assert_eq!(
            find_entry(2).unwrap().subtree_bytes.allocated,
            Bytes::Partial(1_360)
        );
        assert_eq!(
            find_entry(3).unwrap().subtree_bytes.allocated,
            Bytes::Partial(512)
        );
        assert_eq!(
            find_entry(6).unwrap().subtree_bytes.allocated,
            Bytes::Partial(1_024)
        );
        assert_eq!(
            find_entry(9).unwrap().subtree_bytes.allocated,
            Bytes::Unknown
        );

        drop(local_client);
        drop(remote_client);
        drop(api);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn direct_snapshot_limit_falls_back_to_streamed_builder() {
        // Trigger api::Error::DirectSnapshotLimit in load_existing via MAX_PATH_BYTES
        // (256 MiB / 8 = 32 MiB of raw path bytes; 520 entries with 64 KiB names
        // cross the limit rapidly while staying fast in debug SQLite staging).
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let valid = Arc::new(AtomicBool::new(true));

        let pad = "a".repeat(65_536);
        let count = 520usize;
        let mut root_entries = Vec::with_capacity(count);
        for index in 0..count {
            let id = (index + 2) as u64;
            let name = format!("f{index:05}-{pad}");
            let size = (index as u64 + 1) * 10;
            root_entries.push(make_link(
                id,
                1,
                root.join(name),
                EntryKind::File,
                Some(id.into()),
                Some(1),
                known(size, size),
                Some(ts(100 + index as u64)),
                Some(ts(50 + index as u64)),
            ));
        }
        let mut children = HashMap::new();
        children.insert(1, root_entries);

        let (api, worker) = setup_direct_api(&root, children, valid, 16, None);
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());

        // Confirm load_existing itself hits DirectSnapshotLimit on this dataset.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let check_tracker = LoadingTracker::new(LoadingKind::LocalMftRoot);
        let limit_err = runtime
            .block_on(api::direct::snapshot::load_existing(
                &client,
                &root,
                &check_tracker,
            ))
            .unwrap_err();
        assert!(matches!(limit_err, api::Error::DirectSnapshotLimit));

        // Now build_direct_mft_tree must transparently fall back to streaming
        // and return the exact top-3 largest entries plus the omitted count.
        let tracker = LoadingTracker::new(LoadingKind::LocalMftRoot);
        let tree = build_direct_mft_tree(
            &client,
            &root,
            TreeOptions {
                max_depth: 2,
                limit: 3,
                summarize: true,
                sort: TreeSort::Size,
                metric: ByteMetric::Allocated,
            },
            &tracker,
        )
        .unwrap();

        assert_eq!(tree.root.descendants.files, count as u64);
        let expected_total: u64 = (1..=count as u64).map(|n| n * 10).sum();
        assert_eq!(
            tree.root.subtree_bytes.allocated,
            Bytes::Partial(expected_total)
        );
        // Root + top 3 files + "...4197 more"
        assert_eq!(tree.lines.len(), 5);
        let top_ids: Vec<EntryId> = tree.lines[1..4]
            .iter()
            .map(|line| match &line.kind {
                TreeLineKind::Entry { entry, .. } => entry.id,
                TreeLineKind::More { .. } => panic!("expected entry"),
            })
            .collect();
        assert_eq!(
            top_ids,
            vec![
                EntryId((count + 1) as u64),
                EntryId(count as u64),
                EntryId((count - 1) as u64),
            ]
        );
        assert_eq!(
            tree.lines[4].kind,
            TreeLineKind::More {
                omitted: (count - 3) as u64
            }
        );

        drop(client);
        drop(api);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn cancellation_and_api_errors_are_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let mid_cancel_flag = Arc::new(AtomicBool::new(false));
        let mid_cancel =
            LoadingTracker::with_cancellation(LoadingKind::LocalMftRoot, mid_cancel_flag.clone());
        let (api, worker) = setup_direct_api(
            &root,
            build_sample_direct_children(&root),
            valid.clone(),
            1,
            Some((2, mid_cancel_flag)),
        );
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(protected.path().to_owned());

        // 1. Pre-cancelled reporter returns api::Error::Cancelled immediately.
        let pre_cancelled = LoadingTracker::with_cancellation(
            LoadingKind::LocalMftRoot,
            Arc::new(AtomicBool::new(true)),
        );
        let err = build_direct_mft_tree(&client, &root, TreeOptions::default(), &pre_cancelled)
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<api::Error>(),
            Some(api::Error::Cancelled)
        ));

        // 2. Mid-flight cancellation preserves api::Error::Cancelled.
        let err =
            build_direct_mft_tree(&client, &root, TreeOptions::default(), &mid_cancel).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<api::Error>(),
            Some(api::Error::Cancelled)
        ));

        // 3. Cancellation during streamed builder preserves api::Error::Cancelled.
        let stream_cancel = LoadingTracker::with_cancellation(
            LoadingKind::LocalMftRoot,
            Arc::new(AtomicBool::new(true)),
        );
        let err =
            build_direct_mft_tree_streamed(&client, &root, TreeOptions::default(), &stream_cancel)
                .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<api::Error>(),
            Some(api::Error::Cancelled)
        ));

        // 4. Unattached direct path returns api::Error::DirectUnavailable.
        let missing_tracker = LoadingTracker::new(LoadingKind::LocalMftRoot);
        let err = build_direct_mft_tree(
            &client,
            &root.join("does-not-exist"),
            TreeOptions::default(),
            &missing_tracker,
        )
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<api::Error>(),
            Some(api::Error::DirectUnavailable)
        ));

        // 5. Invalidated generation preserves the underlying api::Error cause.
        valid.store(false, Ordering::Release);
        let invalid_tracker = LoadingTracker::new(LoadingKind::LocalMftRoot);
        let err = build_direct_mft_tree(&client, &root, TreeOptions::default(), &invalid_tracker)
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<api::Error>(),
                Some(
                    api::Error::DirectResnapshot
                        | api::Error::DirectUnavailable
                        | api::Error::Response { .. }
                )
            ),
            "expected preserved api::Error, got: {err}"
        );

        drop(client);
        drop(api);
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn rejects_invocation_inside_async_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = crate::index::Index::open(root.join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let client = api::Client::in_process(api);
        let tracker = LoadingTracker::new(LoadingKind::RemoteMftRoot);
        let err =
            build_direct_mft_tree(&client, &root, TreeOptions::default(), &tracker).unwrap_err();
        assert!(err.to_string().contains("outside an async runtime"));
        let err = build_direct_mft_tree_streamed(&client, &root, TreeOptions::default(), &tracker)
            .unwrap_err();
        assert!(err.to_string().contains("outside an async runtime"));
    }

    #[test]
    fn direct_tree_source_rejects_mutated_replay_and_preserves_resnapshot_error() {
        struct MutatingReplay {
            items: Vec<IndexedEntry>,
            omit: Cell<bool>,
        }
        impl DirectoryReplay for MutatingReplay {
            fn visit(
                &self,
                _: &api::DirectDirectoryHandle,
                _: &IndexedEntry,
                _: &dyn Fn() -> bool,
                visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
            ) -> Result<(), index::Error> {
                if !self.omit.get() {
                    for item in &self.items {
                        visit(item.clone())?;
                    }
                }
                Ok(())
            }
        }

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
        let file = make_link(
            2,
            1,
            root.join("only.bin"),
            EntryKind::File,
            Some(2),
            Some(1),
            known(42, 64),
            Some(ts(10)),
            Some(ts(5)),
        );
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let mut stage = DirectTraversalStage::new(handle.id, &root, protected.path()).unwrap();
        stage
            .append(handle.id, std::slice::from_ref(&file), 0)
            .unwrap();
        totals.attach_stage(Arc::new(Mutex::new(stage))).unwrap();
        totals.page(std::slice::from_ref(&file)).unwrap();
        assert!(totals.finish_batch(256).unwrap());

        let generation = totals.settled_generation().unwrap();
        let settled_root = totals
            .project_settled_entry(&provisional_root(&handle), generation, &|| false)
            .unwrap();

        let map_source = DirectMapSource::with_replay(
            &totals,
            handle.clone(),
            generation,
            MutatingReplay {
                items: vec![file],
                omit: Cell::new(true),
            },
        );
        let cancel = || false;
        let mut tree_source = DirectTreeSource::new(&map_source, settled_root, true, &cancel);
        let err = build_tree(&mut tree_source, TreeOptions::default())
            .map_err(frame_error_from_tree)
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<api::Error>(),
            Some(api::Error::DirectResnapshot)
        ));
    }

    #[test]
    fn direct_tree_source_bounds_retained_directories_and_discards_evicted_and_max_depth() {
        struct InMemoryMapSource {
            children: HashMap<EntryId, Vec<IndexedEntry>>,
        }

        impl MapDirectorySource for InMemoryMapSource {
            fn visit_children(
                &self,
                directory: &IndexedEntry,
                _cancel: &dyn Fn() -> bool,
                visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
            ) -> Result<(), index::Error> {
                if let Some(entries) = self.children.get(&directory.entry.id) {
                    for entry in entries {
                        visit(entry.clone())?;
                    }
                }
                Ok(())
            }
        }

        struct ObservingDirectTreeSource<'a, S> {
            inner: DirectTreeSource<'a, S>,
            max_len_before_children: usize,
            discard_calls: usize,
        }

        impl<S: MapDirectorySource> TreeDirectorySource for ObservingDirectTreeSource<'_, S> {
            fn root(&self) -> &Entry {
                self.inner.root()
            }

            fn children(
                &mut self,
                parent: EntryId,
                sort: TreeSort,
                metric: ByteMetric,
                limit: u32,
            ) -> Result<SortedChildren, TreeError> {
                self.max_len_before_children = self
                    .max_len_before_children
                    .max(self.inner.directories.len());
                self.inner.children(parent, sort, metric, limit)
            }

            fn discard_candidate(&mut self, id: EntryId) {
                self.discard_calls += 1;
                self.inner.discard_candidate(id);
            }
        }

        fn make_dir(id: u64, parent: u64, path: PathBuf, bytes: u64) -> IndexedEntry {
            let mut indexed = make_link(
                id,
                parent,
                path,
                EntryKind::Directory,
                Some(id.into()),
                Some(1),
                known(0, 0),
                Some(ts(100 + id)),
                Some(ts(50 + id)),
            );
            indexed.entry.subtree_bytes = known(bytes, bytes);
            indexed
        }

        let root_path = PathBuf::from("/direct-wide");
        let mut root_indexed = IndexedEntry {
            entry: Entry {
                id: EntryId(1),
                parent: None,
                path: root_path.clone(),
                kind: EntryKind::Directory,
                object: Some(ObjectId { volume: 1, file: 1 }),
                observed_bytes: known(0, 0),
                subtree_bytes: known(1_000_000, 1_000_000),
                descendants: Default::default(),
                observed_at: Some(ts(1000)),
                modified_at: Some(ts(500)),
                created_at: Some(ts(100)),
                coverage: crate::snapshot::Coverage::Complete,
                stale: false,
            },
            links: Some(1),
            direct_coverage: crate::snapshot::Coverage::Complete,
            newest_file_mtime: Some(ts(500)),
            earliest_file_birth: Some(ts(100)),
        };
        root_indexed.entry.descendants.directories = 100;

        // Build a directory-heavy 3-level hierarchy:
        // root -> 10 depth-1 dirs -> 10 depth-2 dirs each -> 5 depth-3 dirs each.
        // Without discard_candidate, expanding ~limit directories would retain O(limit^2)
        // entries in `DirectTreeSource::directories`.
        let mut children: HashMap<EntryId, Vec<IndexedEntry>> = HashMap::new();
        let mut next_id = 2u64;
        let mut root_children = Vec::new();
        for d1 in 0..10u64 {
            let d1_id = next_id;
            next_id += 1;
            let d1_path = root_path.join(format!("d{d1:02}"));
            let d1_bytes = (20 - d1) * 10_000;
            root_children.push(make_dir(d1_id, 1, d1_path.clone(), d1_bytes));

            let mut d2_children = Vec::new();
            for d2 in 0..10u64 {
                let d2_id = next_id;
                next_id += 1;
                let d2_path = d1_path.join(format!("sub{d2:02}"));
                let d2_bytes = (20 - d1) * 2_000 + (10 - d2) * 1_000;
                d2_children.push(make_dir(d2_id, d1_id, d2_path.clone(), d2_bytes));

                let mut d3_children = Vec::new();
                for d3 in 0..5u64 {
                    let d3_id = next_id;
                    next_id += 1;
                    let d3_path = d2_path.join(format!("leaf{d3:02}"));
                    let d3_bytes = d2_bytes / 5 + (5 - d3) * 10;
                    d3_children.push(make_dir(d3_id, d2_id, d3_path, d3_bytes));
                }
                children.insert(EntryId(d2_id), d3_children);
            }
            children.insert(EntryId(d1_id), d2_children);
        }
        children.insert(EntryId(1), root_children);

        let map_source = InMemoryMapSource { children };
        let cancel = || false;

        for (max_depth, limit) in [(3, 8), (2, 6), (1, 5), (2, 1), (0, 5), (3, 0)] {
            let options = TreeOptions {
                max_depth,
                limit,
                summarize: true,
                sort: TreeSort::Size,
                metric: ByteMetric::Allocated,
            };
            let mut source = ObservingDirectTreeSource {
                inner: DirectTreeSource::new(&map_source, root_indexed.clone(), true, &cancel),
                max_len_before_children: 0,
                discard_calls: 0,
            };
            let _tree = build_tree(&mut source, options).unwrap();
            assert!(
                source.inner.directories.is_empty(),
                "directories leaked for max_depth={max_depth} limit={limit}: {}",
                source.inner.directories.len()
            );
            assert!(
                source.max_len_before_children <= limit.max(1),
                "directories len before children ({}) exceeded limit ({limit}) for max_depth={max_depth}",
                source.max_len_before_children
            );
            if max_depth >= 2 && limit >= 2 {
                assert!(
                    source.discard_calls > 0,
                    "expected discard_candidate to be invoked for max_depth={max_depth} limit={limit}"
                );
            }
        }

        // Also verify summarize=false leaves DirectTreeSource::directories completely empty.
        let mut full_source = ObservingDirectTreeSource {
            inner: DirectTreeSource::new(&map_source, root_indexed, true, &cancel),
            max_len_before_children: 0,
            discard_calls: 0,
        };
        let _full = build_tree(
            &mut full_source,
            TreeOptions {
                max_depth: 2,
                limit: 1,
                summarize: false,
                sort: TreeSort::SizeAscending,
                metric: ByteMetric::Allocated,
            },
        )
        .unwrap();
        assert!(full_source.inner.directories.is_empty());
    }
}
