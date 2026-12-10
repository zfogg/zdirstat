use crate::{
    loading::{LoadingKind, LoadingProgress, LoadingSource, LoadingTracker},
    scan::{
        ScanEvent,
        preview::{IncrementalSnapshotSource, ProgressiveSnapshot},
        progressive::{LoadingEvent, LoadingScan},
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

    pub fn start(root: PathBuf, ntfs_mft: bool) -> io::Result<Self> {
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
                let initial = Self::placeholder(&root).ok();
                let scan = LoadingScan::start(root, ntfs_mft, 4096);
                let mut preview = Some(ProgressiveSnapshot::new(PREVIEW_LIMIT));
                let mut next = Instant::now();
                let mut generation = 0;
                let mut found = 0u64;
                let mut sized = 0u64;
                let mut discovery_finished = false;
                let mut denied = None;
                loop {
                    if cancelled.load(Ordering::Acquire) {
                        scan.cancel();
                        return;
                    }
                    let event = match scan.try_recv() {
                        Ok(event) => event,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            state.active = false;
                            state.problem = Some("scan worker stopped before completion".into());
                            updates.send_replace(state);
                            return;
                        }
                    };
                    let borrowed = match &event {
                        LoadingEvent::Reset {
                            generation: next_generation,
                        } => {
                            generation = *next_generation;
                            found = 0;
                            sized = 0;
                            discovery_finished = false;
                            preview = Some(ProgressiveSnapshot::new(PREVIEW_LIMIT));
                            state.snapshot = initial.clone();
                            state.problem = None;
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: 0,
                                total: None,
                            };
                            None
                        }
                        LoadingEvent::Started { .. } => {
                            state.progress.kind = LoadingKind::Files;
                            None
                        }
                        LoadingEvent::Records {
                            completed, total, ..
                        } => {
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Mft,
                                completed: *completed,
                                total: *total,
                            };
                            None
                        }
                        LoadingEvent::FileFound {
                            generation: current,
                        } if *current == generation => {
                            found += 1;
                            None
                        }
                        LoadingEvent::DiscoveryFinished {
                            generation: current,
                        } if *current == generation => {
                            discovery_finished = true;
                            None
                        }
                        LoadingEvent::Observation {
                            generation: current,
                            observation,
                        } if *current == generation => {
                            if observation.kind == EntryKind::File {
                                sized += 1;
                            }
                            state.progress = LoadingProgress {
                                kind: LoadingKind::Files,
                                completed: sized,
                                total: discovery_finished.then_some(found),
                            };
                            Some(ScanEvent::Observed(observation))
                        }
                        LoadingEvent::Issue {
                            generation: current,
                            issue,
                        } if *current == generation => {
                            if issue.kind == io::ErrorKind::PermissionDenied {
                                denied = Some(format!(
                                    "Permission denied while scanning {:?}: {}",
                                    issue.path, issue.message
                                ));
                                scan.cancel();
                            }
                            Some(ScanEvent::Issue(issue))
                        }
                        LoadingEvent::DirectoryFinished {
                            generation: current,
                            path,
                            coverage,
                        } if *current == generation => Some(ScanEvent::DirectoryFinished {
                            path,
                            coverage: *coverage,
                        }),
                        LoadingEvent::Finished {
                            generation: current,
                            ..
                        } if *current == generation => None,
                        _ => None,
                    };
                    if let Some(event) = borrowed
                        && let Some(builder) = &mut preview
                        && let Err(error) = builder.accept(event)
                    {
                        state.problem = Some(error.to_string());
                        preview = None;
                    }
                    if let LoadingEvent::Finished {
                        generation: current,
                        result,
                    } = event
                        && current == generation
                    {
                        state.active = false;
                        state.progress = LoadingProgress {
                            kind: LoadingKind::Files,
                            completed: sized,
                            total: Some(found.max(sized)),
                        };
                        match (denied, result) {
                            (Some(error), _) => state.problem = Some(error),
                            (None, Ok(snapshot)) => {
                                state.snapshot = Some(Arc::new(snapshot));
                                state.problem = None;
                            }
                            (None, Err(error)) => state.problem = Some(error.to_string()),
                        }
                        updates.send_replace(state);
                        return;
                    }
                    if denied.is_some() {
                        state.active = false;
                        state.problem = denied;
                        updates.send_replace(state);
                        return;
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
                        updates.send_replace(state.clone());
                        next = Instant::now() + PREVIEW_INTERVAL;
                    }
                }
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
