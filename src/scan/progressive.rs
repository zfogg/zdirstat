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

use super::{NativeSnapshotProvider, Observation, ScanEvent};
use crate::snapshot::{Coverage, ScanIssue, Snapshot};

#[derive(Debug)]
pub enum LoadingEvent {
    Reset {
        generation: u64,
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
                NativeSnapshotProvider.scan(&root, None, &mut visit)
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
    fn bounded_native_stream_reports_files_and_completion() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"abc").unwrap();
        let scan = LoadingScan::start(dir.path().to_owned(), false, 1);
        let mut found = 0;
        let mut sized = 0;
        let mut discovery = false;
        loop {
            let event = scan.receiver.recv_timeout(Duration::from_secs(20)).unwrap();
            match event {
                LoadingEvent::FileFound { .. } => found += 1,
                LoadingEvent::Observation { observation, .. }
                    if observation.kind == EntryKind::File =>
                {
                    sized += 1
                }
                LoadingEvent::DiscoveryFinished { .. } => discovery = true,
                LoadingEvent::Finished { result, .. } => {
                    result.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert_eq!((found, sized, discovery), (1, 1, true));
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
