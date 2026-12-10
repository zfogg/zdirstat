use crate::{
    loading::{LoadingKind, LoadingProgress, LoadingSource, LoadingTracker},
    scan::{
        NativeSnapshotProvider, ScanEvent,
        progressive::{IncrementalSnapshotSource, ProgressiveSnapshot},
    },
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, Snapshot,
        SnapshotTimes,
    },
};
use std::{
    io,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::watch;

const PREVIEW_LIMIT: usize = 100_000;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(super) struct LocalScanView {
    pub snapshot: Option<Arc<Snapshot>>,
    pub progress: LoadingProgress,
    pub active: bool,
    pub following: bool,
    pub problem: Option<String>,
}

pub(super) struct LocalScanFeed {
    pub view: watch::Receiver<LocalScanView>,
    stop: Arc<AtomicBool>,
}

impl LocalScanFeed {
    pub fn placeholder(root: &std::path::Path) -> io::Result<Arc<Snapshot>> {
        let started = SystemTime::now();
        let placeholder = Snapshot::new(
            EntryId(1),
            [Entry {
                id: EntryId(1),
                parent: None,
                path: root.to_path_buf(),
                kind: EntryKind::Directory,
                object: None,
                observed_bytes: ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                },
                subtree_bytes: ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                },
                descendants: Counts::default(),
                observed_at: None,
                modified_at: None,
                created_at: None,
                coverage: Coverage::Unobserved,
                stale: false,
            }],
            SnapshotTimes {
                started_at: started,
                finished_at: started,
                reference_at: started,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .map_err(io::Error::other)?;
        Ok(Arc::new(placeholder))
    }

    pub fn start(root: PathBuf) -> io::Result<Self> {
        let tracker = Arc::new(LoadingTracker::new(LoadingKind::Files));
        let initial = LocalScanView {
            snapshot: None,
            progress: tracker.progress(),
            active: true,
            following: false,
            problem: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        thread::Builder::new()
            .name("zdirstat-local-scan".into())
            .spawn(move || {
                let mut state = updates.borrow().clone();
                let mut preview = Some(ProgressiveSnapshot::new(PREVIEW_LIMIT));
                let mut next = Instant::now();
                let mut denied = None;
                let result = NativeSnapshotProvider.scan(&root, None, |event| {
                    if cancelled.load(Ordering::Acquire) {
                        return ControlFlow::Break(());
                    }
                    if let ScanEvent::Observed(observation) = &event
                        && observation.kind == EntryKind::File
                    {
                        tracker.advance(1);
                    }
                    if let ScanEvent::Issue(issue) = &event
                        && issue.kind == io::ErrorKind::PermissionDenied
                    {
                        denied = Some(format!(
                            "Permission denied while scanning {:?}: {}",
                            issue.path, issue.message
                        ));
                        return ControlFlow::Break(());
                    }
                    if let Some(builder) = &mut preview
                        && let Err(error) = builder.accept(event)
                    {
                        state.problem = Some(error.to_string());
                        preview = None;
                    }
                    if Instant::now() >= next {
                        if let Some(builder) = &mut preview {
                            match builder.snapshot() {
                                Ok(Some(snapshot)) => state.snapshot = Some(Arc::new(snapshot)),
                                Ok(None) => {}
                                Err(error) => {
                                    state.problem = Some(error.to_string());
                                    preview = None;
                                }
                            }
                        }
                        state.progress = tracker.progress();
                        updates.send_replace(state.clone());
                        next = Instant::now() + PREVIEW_INTERVAL;
                    }
                    ControlFlow::Continue(())
                });
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                state.active = false;
                tracker.finish();
                state.progress = tracker.progress();
                match (denied, result) {
                    (Some(error), _) => state.problem = Some(error),
                    (None, Ok(snapshot)) => {
                        state.snapshot = Some(Arc::new(snapshot));
                        state.problem = None;
                    }
                    (None, Err(error)) => state.problem = Some(error.to_string()),
                }
                updates.send_replace(state);
            })?;
        Ok(Self { view, stop })
    }

    /// Load and follow a locally readable committed index without the API.
    pub fn start_index(root: PathBuf, database: PathBuf) -> io::Result<Self> {
        use crate::loading::SnapshotSource;
        let tracker = Arc::new(LoadingTracker::new(LoadingKind::LocalIndex));
        let initial = LocalScanView {
            snapshot: None,
            progress: tracker.progress(),
            active: true,
            following: true,
            problem: None,
        };
        let (updates, view) = watch::channel(initial);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let sampler_stop = stop.clone();
        let sampler_tracker = tracker.clone();
        let sampler_updates = updates.clone();
        thread::Builder::new()
            .name("zdirstat-index-progress".into())
            .spawn(move || {
                while !sampler_stop.load(Ordering::Acquire) {
                    thread::sleep(PREVIEW_INTERVAL);
                    sampler_updates.send_if_modified(|state| {
                        if !state.active {
                            return false;
                        }
                        state.progress = sampler_tracker.progress();
                        true
                    });
                }
            })?;
        thread::Builder::new()
            .name("zdirstat-local-index".into())
            .spawn(move || {
                let mut last = None;
                while !cancelled.load(Ordering::Acquire) {
                    let revision =
                        crate::index::Index::read_existing(&database).map(|read| read.watermark());
                    match revision {
                        Ok(revision) if last != Some(revision) => {
                            tracker.reset();
                            updates.send_modify(|state| {
                                state.active = true;
                                state.problem = None;
                            });
                            let mut source = crate::index::source::LocalIndexSource {
                                database: database.clone(),
                                requested: root.clone(),
                            };
                            let result =
                                source.load(tracker.as_ref(), &mut |_| ControlFlow::Continue(()));
                            updates.send_modify(|state| {
                                state.active = false;
                                state.progress = tracker.progress();
                                match result {
                                    Ok(snapshot) => {
                                        state.snapshot = Some(Arc::new(snapshot));
                                        state.problem = None;
                                    }
                                    Err(error) => state.problem = Some(error.to_string()),
                                }
                            });
                            last = Some(revision);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            updates.send_modify(|state| {
                                state.active = false;
                                state.problem = Some(error.to_string());
                            });
                        }
                    }
                    thread::sleep(PREVIEW_INTERVAL);
                }
            })?;
        Ok(Self { view, stop })
    }
}
impl Drop for LocalScanFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
