//! Owned, bounded scan events for an interactive loading adapter.
//!
//! Record progress describes the volume MFT, while file counts describe the
//! requested root. Consumers must discard provisional state on a new generation.
use std::{
    io,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use super::{DustSnapshotProvider, NativeSnapshotProvider, Observation, ScanEvent};
use crate::snapshot::{Coverage, ScanIssue, Snapshot};

#[derive(Debug)]
pub enum LoadingEvent {
    Reset {
        generation: u64,
    },
    FallbackReason {
        generation: u64,
        reason: &'static str,
    },
    Started {
        generation: u64,
        root: PathBuf,
    },
    Records {
        generation: u64,
        completed: u64,
        total: Option<u64>,
        verifying: bool,
    },
    FileFound {
        generation: u64,
    },
    DiscoveryFinished {
        generation: u64,
    },
    Observation {
        generation: u64,
        observation: Observation,
    },
    Issue {
        generation: u64,
        issue: ScanIssue,
    },
    DirectoryFinished {
        generation: u64,
        path: PathBuf,
        coverage: Coverage,
    },
    Provider {
        generation: u64,
        name: &'static str,
    },
    ProviderStarting {
        generation: u64,
        name: &'static str,
    },
    Finished {
        generation: u64,
        result: io::Result<Snapshot>,
    },
}

/// Owns one worker and a fixed-capacity event queue. Dropping it cancels the scan.
pub struct LoadingScan {
    receiver: Receiver<LoadingEvent>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

/// A filesystem scan that publishes bounded root pages. The final snapshot
/// comes from the scanner itself.
pub struct LoadingScanSource {
    pub root: PathBuf,
    pub ntfs_mft: bool,
    pub allow_partial_root: bool,
    pub apparent_only: bool,
}

/// A memory-only preview omits file sizes when identity or its budget is unavailable.
pub const MEMORY_PREVIEW_PARTIAL_MESSAGE: &str = super::root_preview::PARTIAL_MESSAGE;

enum ScanPreview {
    Disk(Box<crate::index::preview::PreviewIndex>),
    Memory(Box<super::root_preview::RootPreview>),
}

impl ScanPreview {
    fn new(root: &std::path::Path) -> io::Result<Self> {
        let parent = crate::index::preview::PreviewIndex::default_staging_parent()?;
        if preview_is_inside_root(root, &parent)? {
            return Ok(Self::Memory(Box::new(
                super::root_preview::RootPreview::new(root.to_owned()),
            )));
        }
        let preview = crate::index::preview::PreviewIndex::new(root.to_owned())?;
        if preview_is_inside_root(root, &preview.database())? {
            return Ok(Self::Memory(Box::new(
                super::root_preview::RootPreview::new(root.to_owned()),
            )));
        }
        Ok(Self::Disk(Box::new(preview)))
    }

    fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<bool> {
        match self {
            Self::Disk(preview) => {
                preview.accept(event)?;
                Ok(true)
            }
            Self::Memory(preview) => preview.accept(event),
        }
    }

    fn snapshot(&mut self, generation: u64) -> io::Result<Option<Snapshot>> {
        match self {
            Self::Disk(preview) => preview.root_snapshot(generation),
            Self::Memory(preview) => preview.snapshot(),
        }
    }
}

fn preview_is_inside_root(root: &std::path::Path, database: &std::path::Path) -> io::Result<bool> {
    let root = std::fs::canonicalize(root)?;
    let database = std::fs::canonicalize(database)?;
    #[cfg(windows)]
    {
        let root = PathBuf::from(dunce::simplified(&root).to_string_lossy().to_lowercase());
        let database = PathBuf::from(
            dunce::simplified(&database)
                .to_string_lossy()
                .to_lowercase(),
        );
        Ok(database.starts_with(root))
    }
    #[cfg(not(windows))]
    {
        Ok(database.starts_with(root))
    }
}

impl crate::loading::SnapshotSource for LoadingScanSource {
    fn load(
        &mut self,
        progress: &dyn crate::loading::LoadingReporter,
        _: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_with_invalidation(progress, &mut |_| ControlFlow::Continue(()))
    }

    fn load_with_invalidation(
        &mut self,
        progress: &dyn crate::loading::LoadingReporter,
        publish: &mut dyn FnMut(Option<Snapshot>) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let result = self.run(progress, publish);
        if result.is_err() {
            let _ = publish(None);
        }
        result.map_err(Into::into)
    }
}

impl LoadingScanSource {
    fn run(
        &self,
        progress: &dyn crate::loading::LoadingReporter,
        publish: &mut dyn FnMut(Option<Snapshot>) -> ControlFlow<()>,
    ) -> io::Result<Snapshot> {
        use crate::{
            flow::{InputFlowThrottle, TimedGate},
            loading::{LoadingKind, LoadingProgress},
        };
        if progress.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
        }
        let mut preview = ScanPreview::new(&self.root)?;
        if progress.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
        }
        let scan = LoadingScan::start_with_apparent(
            self.root.clone(),
            self.ntfs_mft,
            self.apparent_only,
            4096,
        );
        let mut gate = TimedGate::new(Duration::from_millis(500), std::time::Instant::now());
        let mut generation = 0;
        let mut found = 0u64;
        let mut sized = 0u64;
        let mut invalid = false;
        loop {
            if progress.is_cancelled() {
                scan.cancel();
                return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
            }
            let event = match scan.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty) => {
                    if gate.take_ready(std::time::Instant::now())
                        && let Some(snapshot) = preview.snapshot(generation)?
                        && publish(Some(snapshot)).is_break()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "scan preview cancelled",
                        ));
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::other("scan worker stopped before completion"));
                }
            };
            let borrowed = match &event {
                LoadingEvent::Reset { generation: next } => {
                    generation = *next;
                    found = 0;
                    sized = 0;
                    preview = ScanPreview::new(&self.root)?;
                    invalid = false;
                    if publish(None).is_break() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "scan preview cancelled",
                        ));
                    }
                    progress.set_progress(LoadingProgress {
                        kind: LoadingKind::Files,
                        completed: 0,
                        total: Some(0),
                    });
                    None
                }
                LoadingEvent::Records {
                    generation: current,
                    completed,
                    total,
                    ..
                } if *current == generation => {
                    progress.set_progress(LoadingProgress {
                        kind: LoadingKind::Mft,
                        completed: *completed,
                        total: *total,
                    });
                    None
                }
                LoadingEvent::FileFound {
                    generation: current,
                } if *current == generation => {
                    found = found.saturating_add(1);
                    progress.set_progress(LoadingProgress {
                        kind: LoadingKind::Files,
                        completed: sized,
                        total: Some(found.max(sized)),
                    });
                    Some(ScanEvent::FileFound)
                }
                LoadingEvent::DiscoveryFinished {
                    generation: current,
                } if *current == generation => Some(ScanEvent::DiscoveryFinished),
                LoadingEvent::Observation {
                    generation: current,
                    observation,
                } if *current == generation => {
                    if observation.kind == crate::snapshot::EntryKind::File {
                        sized = sized.saturating_add(1);
                    }
                    progress.set_progress(LoadingProgress {
                        kind: LoadingKind::Files,
                        completed: sized,
                        total: Some(found.max(sized)),
                    });
                    Some(ScanEvent::Observed(observation))
                }
                LoadingEvent::Issue {
                    generation: current,
                    issue,
                } if *current == generation => {
                    if issue.kind == io::ErrorKind::PermissionDenied
                        && (!self.allow_partial_root || issue.path == self.root)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("{:?}: {}", issue.path, issue.message),
                        ));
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
                _ => None,
            };
            if let Some(event) = borrowed {
                let changed = matches!(
                    event,
                    ScanEvent::Observed(_)
                        | ScanEvent::DirectoryFinished { .. }
                        | ScanEvent::Issue(_)
                );
                let valid = preview.accept(event)?;
                if !valid && !invalid {
                    invalid = true;
                    if publish(None).is_break() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "scan preview cancelled",
                        ));
                    }
                }
                if changed {
                    gate.changed();
                }
                if gate.take_ready(std::time::Instant::now())
                    && let Some(snapshot) = preview.snapshot(generation)?
                    && publish(Some(snapshot)).is_break()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "scan preview cancelled",
                    ));
                }
            }
            if let LoadingEvent::Finished {
                generation: current,
                result,
            } = event
                && current == generation
            {
                let snapshot = result?;
                if let Some(issue) = snapshot.issues().iter().find(|issue| {
                    issue.kind == io::ErrorKind::PermissionDenied
                        && (!self.allow_partial_root || issue.path == self.root)
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("{:?}: {}", issue.path, issue.message),
                    ));
                }
                if snapshot.root().kind != crate::snapshot::EntryKind::Directory {
                    return Err(io::Error::other(
                        "the resolved root changed before scanning",
                    ));
                }
                progress.finish();
                return Ok(snapshot);
            }
        }
    }
}

fn send(
    sender: &SyncSender<LoadingEvent>,
    cancelled: &AtomicBool,
    mut event: LoadingEvent,
) -> bool {
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return false;
        }
        match sender.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(value)) => {
                event = value;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl LoadingScan {
    pub fn start(root: PathBuf, ntfs_mft: bool, capacity: usize) -> Self {
        Self::start_with_apparent(root, ntfs_mft, false, capacity)
    }

    pub fn start_with_apparent(
        root: PathBuf,
        ntfs_mft: bool,
        apparent_only: bool,
        capacity: usize,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            let mut generation = 0;
            let mut visit = |event: ScanEvent<'_>| {
                let event = match event {
                    ScanEvent::Fallback => {
                        generation += 1;
                        Some(LoadingEvent::Reset { generation })
                    }
                    ScanEvent::FallbackReason(reason) => {
                        Some(LoadingEvent::FallbackReason { generation, reason })
                    }
                    ScanEvent::Started(root) => Some(LoadingEvent::Started {
                        generation,
                        root: root.to_owned(),
                    }),
                    ScanEvent::MftProgress {
                        processed,
                        total,
                        verifying,
                    } => Some(LoadingEvent::Records {
                        generation,
                        completed: processed,
                        total: Some(total),
                        verifying,
                    }),
                    ScanEvent::Discovering => None,
                    ScanEvent::FileFound => Some(LoadingEvent::FileFound { generation }),
                    ScanEvent::DiscoveryFinished => {
                        Some(LoadingEvent::DiscoveryFinished { generation })
                    }
                    ScanEvent::Observed(observation) => Some(LoadingEvent::Observation {
                        generation,
                        observation: observation.clone(),
                    }),
                    ScanEvent::Issue(issue) => Some(LoadingEvent::Issue {
                        generation,
                        issue: issue.clone(),
                    }),
                    ScanEvent::DirectoryFinished { path, coverage } => {
                        Some(LoadingEvent::DirectoryFinished {
                            generation,
                            path: path.to_owned(),
                            coverage,
                        })
                    }
                    ScanEvent::ProviderStarting(name) => {
                        Some(LoadingEvent::ProviderStarting { generation, name })
                    }
                    ScanEvent::Provider(name) => Some(LoadingEvent::Provider { generation, name }),
                    ScanEvent::TraversalFinished => None,
                };
                if worker_cancelled.load(Ordering::Relaxed)
                    || event.is_some_and(|event| !send(&sender, &worker_cancelled, event))
                {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            let result = if ntfs_mft {
                NativeSnapshotProvider.scan_with_ntfs(&root, None, &mut visit)
            } else {
                let _ = send(
                    &sender,
                    &worker_cancelled,
                    LoadingEvent::Started {
                        generation: 0,
                        root: root.clone(),
                    },
                );
                let _ = send(
                    &sender,
                    &worker_cancelled,
                    LoadingEvent::Provider {
                        generation: 0,
                        name: "dust",
                    },
                );
                let progress = |observation: &Observation| {
                    if observation.kind == crate::snapshot::EntryKind::File
                        && !send(
                            &sender,
                            &worker_cancelled,
                            LoadingEvent::FileFound { generation: 0 },
                        )
                    {
                        worker_cancelled.store(true, Ordering::Relaxed);
                        return;
                    }
                    if !send(
                        &sender,
                        &worker_cancelled,
                        LoadingEvent::Observation {
                            generation: 0,
                            observation: observation.clone(),
                        },
                    ) {
                        worker_cancelled.store(true, Ordering::Relaxed);
                    }
                };
                match DustSnapshotProvider.dust_try_open_progressive(
                    &root,
                    !apparent_only,
                    &worker_cancelled,
                    &progress,
                ) {
                    Ok(Some(snapshot)) => {
                        let _ = send(
                            &sender,
                            &worker_cancelled,
                            LoadingEvent::DiscoveryFinished { generation: 0 },
                        );
                        Ok(snapshot)
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
                    Ok(None) | Err(_) => {
                        if visit(ScanEvent::Fallback).is_break() {
                            Err(io::Error::new(io::ErrorKind::Interrupted, "scan stopped"))
                        } else {
                            NativeSnapshotProvider.scan(&root, None, &mut visit)
                        }
                    }
                }
            };
            let _ = send(
                &sender,
                &worker_cancelled,
                LoadingEvent::Finished { generation, result },
            );
        });
        Self {
            receiver,
            cancelled,
            worker: Some(worker),
        }
    }

    pub fn try_recv(&self) -> Result<LoadingEvent, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for LoadingScan {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::EntryKind;

    #[test]
    fn staging_guard_detects_a_database_under_the_scan_root() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let nested = root.join("temporary");
        std::fs::create_dir_all(&nested).unwrap();
        let inside = nested.join("preview.db");
        let outside = fixture.path().join("other.db");
        std::fs::write(&inside, []).unwrap();
        std::fs::write(&outside, []).unwrap();
        assert!(preview_is_inside_root(&root, &root).unwrap());
        assert!(preview_is_inside_root(&root, &inside).unwrap());
        assert!(!preview_is_inside_root(&root, &outside).unwrap());
    }

    #[test]
    fn local_scan_source_publishes_provisional_pages_and_final_snapshot() {
        use crate::loading::{LoadingKind, LoadingTracker, SnapshotSource};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/file"), b"hello").unwrap();
        let mut source = LoadingScanSource {
            root: root.clone(),
            ntfs_mft: false,
            allow_partial_root: false,
            apparent_only: false,
        };
        let tracker = LoadingTracker::new(LoadingKind::Files);
        let mut frames = Vec::new();
        let snapshot = source
            .load_with_invalidation(&tracker, &mut |frame| {
                if let Some(frame) = frame {
                    frames.push(frame);
                }
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(!frames.is_empty());
        assert!(
            frames
                .iter()
                .all(|frame| frame.root().coverage != Coverage::Complete)
        );
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("nested/file"))
        );
    }

    #[test]
    fn local_scan_source_cancels_when_preview_is_rejected() {
        use crate::loading::{LoadingKind, LoadingTracker, SnapshotSource};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let mut source = LoadingScanSource {
            root,
            ntfs_mft: false,
            allow_partial_root: false,
            apparent_only: false,
        };
        let tracker = LoadingTracker::new(LoadingKind::Files);
        let error = source
            .load_with_invalidation(&tracker, &mut |frame| {
                if frame.is_some() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    }

    #[test]
    fn local_scan_source_honors_cooperative_cancellation() {
        use crate::loading::{LoadingKind, LoadingTracker, SnapshotSource};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let tracker = LoadingTracker::with_cancellation(LoadingKind::Files, cancelled.clone());
        let mut source = LoadingScanSource {
            root,
            ntfs_mft: false,
            allow_partial_root: false,
            apparent_only: false,
        };
        let error = source
            .load_with_invalidation(&tracker, &mut |frame| {
                if frame.is_some() {
                    cancelled.store(true, Ordering::Release);
                }
                ControlFlow::Continue(())
            })
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    }

    #[test]
    fn bounded_dust_stream_reports_parent_first_preview_and_completion() {
        use crate::scan::preview::{IncrementalSnapshotSource, ProgressiveSnapshot};
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("a"), b"abc").unwrap();
        let scan = LoadingScan::start(dir.path().to_owned(), false, 1);
        let mut found = 0;
        let mut sized = 0;
        let mut discovery = false;
        let mut dust = false;
        let mut preview = ProgressiveSnapshot::new(100);
        loop {
            let event = scan.receiver.recv_timeout(Duration::from_secs(20)).unwrap();
            match event {
                LoadingEvent::FileFound { .. } => found += 1,
                LoadingEvent::Provider { name: "dust", .. } => dust = true,
                LoadingEvent::Observation { observation, .. } => {
                    preview.accept(ScanEvent::Observed(&observation)).unwrap();
                    if observation.kind == EntryKind::File {
                        sized += 1;
                    }
                }
                LoadingEvent::DiscoveryFinished { .. } => discovery = true,
                LoadingEvent::Finished { generation, result } => {
                    assert_eq!(generation, 0, "Dust unexpectedly fell back");
                    result.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert_eq!((found, sized, discovery), (1, 1, true));
        assert!(dust);
        let preview = preview.snapshot().unwrap().unwrap();
        assert_eq!(preview.root().descendants.files, 1);
        assert!(matches!(
            preview.root().subtree_bytes.apparent,
            crate::snapshot::Bytes::Partial(3)
        ));
    }

    #[test]
    fn dropping_a_full_stream_cancels_without_waiting_for_a_consumer() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..30 {
            std::fs::write(dir.path().join(i.to_string()), b"x").unwrap();
        }
        let scan = LoadingScan::start(dir.path().to_owned(), false, 1);
        std::thread::sleep(Duration::from_millis(50));
        drop(scan);
    }
}
