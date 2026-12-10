//! Shared progress model for scans, local index reads and remote loading.
use crate::flow::{InputFlowThrottle, TimedGate};
use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadingKind {
    Files,
    Mft,
    LocalIndex,
    RemoteIndex,
}
impl LoadingKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Files => "Scanning files",
            Self::Mft => "Scanning MFT",
            Self::LocalIndex => "Loading index",
            Self::RemoteIndex => "Loading index from server",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadingProgress {
    pub kind: LoadingKind,
    pub completed: u64,
    pub total: Option<u64>,
}

/// Implemented by every producer that can report work in progress.
pub trait LoadingSource: Send + Sync {
    fn progress(&self) -> LoadingProgress;
}

/// Receives progress without tying a producer to a particular terminal or UI.
pub trait LoadingReporter: Send + Sync {
    fn advance(&self, count: u64);
    fn finish(&self);
}

/// A source can load a snapshot and optionally emit provisional snapshots.
pub trait SnapshotSource: Send {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(crate::snapshot::Snapshot) -> std::ops::ControlFlow<()>,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>>;
}

/// A small, lock-free progress source shared with a worker thread.
pub struct LoadingTracker {
    kind: LoadingKind,
    completed: AtomicU64,
    total: AtomicU64,
}
impl LoadingTracker {
    pub fn new(kind: LoadingKind) -> Self {
        Self {
            kind,
            completed: AtomicU64::new(0),
            total: AtomicU64::new(u64::MAX),
        }
    }
    pub fn advance(&self, count: u64) {
        self.completed.fetch_add(count, Ordering::Relaxed);
    }
    pub fn reset(&self) {
        self.completed.store(0, Ordering::Relaxed);
        self.total.store(u64::MAX, Ordering::Relaxed);
    }
    pub fn finish(&self) {
        self.total
            .store(self.completed.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}
impl LoadingSource for LoadingTracker {
    fn progress(&self) -> LoadingProgress {
        let total = self.total.load(Ordering::Relaxed);
        LoadingProgress {
            kind: self.kind,
            completed: self.completed.load(Ordering::Relaxed),
            total: (total != u64::MAX).then_some(total),
        }
    }
}

impl LoadingReporter for LoadingTracker {
    fn advance(&self, count: u64) {
        Self::advance(self, count);
    }
    fn finish(&self) {
        Self::finish(self);
    }
}

/// A terminal animation owns its worker and restores the status line on drop.
pub struct TerminalLoading {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}
impl TerminalLoading {
    pub fn start(source: Arc<dyn LoadingSource>, enabled: bool, unicode: bool) -> Self {
        let (stop, stopped) = mpsc::channel();
        let worker = if enabled && io::stderr().is_terminal() {
            thread::Builder::new()
                .name("zdirstat-loading".into())
                .spawn(move || {
                    let start = Instant::now();
                    let mut data_gate = TimedGate::new(Duration::from_millis(500), start);
                    let mut view = source.progress();
                    let mut frame = 0usize;
                    let mut shown = false;
                    loop {
                        let now = Instant::now();
                        data_gate.changed();
                        if data_gate.take_ready(now) {
                            view = source.progress();
                        }
                        if now.duration_since(start) >= Duration::from_millis(150) {
                            let icons = if unicode {
                                ["ᗧ···", "ᗣ ··", "· ᗧ·", "·· ᗣ"]
                            } else {
                                [">...", "> ..", ". >.", ".. >"]
                            };
                            let total = view
                                .total
                                .map_or_else(|| "?".into(), |total| total.to_string());
                            let mut stderr = io::stderr().lock();
                            let _ = write!(
                                stderr,
                                "\r\x1b[2K{} {}/{}  {}",
                                view.kind.label(),
                                view.completed,
                                total,
                                icons[frame % icons.len()]
                            );
                            let _ = stderr.flush();
                            shown = true;
                            frame += 1;
                        }
                        if stopped.recv_timeout(Duration::from_millis(100)).is_ok() {
                            break;
                        }
                    }
                    if shown {
                        let mut stderr = io::stderr().lock();
                        let _ = write!(stderr, "\r\x1b[2K");
                        let _ = stderr.flush();
                    }
                })
                .ok()
        } else {
            None
        };
        Self {
            stop: Some(stop),
            worker,
        }
    }
}
impl Drop for TerminalLoading {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_totals_remain_unknown_until_work_finishes() {
        let tracker = LoadingTracker::new(LoadingKind::Files);
        tracker.advance(3);
        assert_eq!(
            tracker.progress(),
            LoadingProgress {
                kind: LoadingKind::Files,
                completed: 3,
                total: None
            }
        );
        tracker.finish();
        assert_eq!(tracker.progress().total, Some(3));
    }
}
