//! Shared progress model for scans, local index reads and remote loading.
use crate::flow::{InputFlowThrottle, TimedGate};
use std::{
    future::Future,
    io::{self, IsTerminal, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// CLI map previews and the loading animation share the same terminal even
// though they write to different streams. Serialize whole terminal updates.
static TERMINAL_OUTPUT: Mutex<()> = Mutex::new(());

pub fn terminal_output_guard() -> std::sync::MutexGuard<'static, ()> {
    TERMINAL_OUTPUT
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InactivityTimeout;

/// Bound an operation by inactivity. Only increasing completed work extends
/// the deadline; repeated reports and a closed progress channel do not.
pub async fn timeout_on_inactivity<F: Future>(
    initial: Duration,
    idle: Duration,
    mut activity: tokio::sync::watch::Receiver<u64>,
    future: F,
) -> Result<F::Output, InactivityTimeout> {
    let mut completed = *activity.borrow_and_update();
    let timer = tokio::time::sleep(initial);
    tokio::pin!(future, timer);
    let mut open = true;
    loop {
        tokio::select! {
            result = &mut future => return Ok(result),
            _ = &mut timer => return Err(InactivityTimeout),
            changed = activity.changed(), if open => {
                if changed.is_err() {
                    open = false;
                } else {
                    let next = *activity.borrow_and_update();
                    if next > completed {
                        completed = next;
                        timer.as_mut().reset(tokio::time::Instant::now() + idle);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadingKind {
    Files,
    /// A client-side display phase; this is never sent over the wire.
    #[serde(skip)]
    RecheckingFiles,
    /// The indexer is committing; completed counts observed entries, not writes.
    #[serde(skip)]
    SavingIndex,
    Mft,
    LocalIndex,
    IndexMigration,
    RemoteIndex,
    RemoteIndexBytes,
    /// Client-side labels for a socket-free MFT reader.
    #[serde(skip)]
    LocalMftRoot,
    #[serde(skip)]
    LocalMftDirectory,
    RemoteMftRoot,
    RemoteMftDirectory,
}
impl LoadingKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Files => "Scanning files",
            Self::RecheckingFiles => "Rechecking files",
            Self::SavingIndex => "Saving index",
            Self::Mft => "Scanning MFT",
            Self::LocalIndex => "Loading index",
            Self::IndexMigration => "Copying index",
            Self::RemoteIndex => "Loading index from server",
            Self::RemoteIndexBytes => "Downloading index bytes",
            Self::LocalMftRoot => "Checking local MFT root entries",
            Self::LocalMftDirectory => "Loading local MFT directory entries",
            Self::RemoteMftRoot => "Checking server MFT root entries",
            Self::RemoteMftDirectory => "Loading server MFT directory entries",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoadingProgress {
    pub kind: LoadingKind,
    pub completed: u64,
    pub total: Option<u64>,
}

/// Tracks file discovery separately from volume-wide MFT record progress.
#[derive(Default)]
pub struct ScanCounts {
    found: u64,
    sized: u64,
}

impl ScanCounts {
    pub fn observe(&mut self, event: &crate::scan::ScanEvent<'_>) -> Option<LoadingProgress> {
        use crate::scan::ScanEvent;
        match event {
            ScanEvent::MftProgress {
                processed, total, ..
            } => Some(LoadingProgress {
                kind: LoadingKind::Mft,
                completed: *processed,
                total: Some(*total),
            }),
            ScanEvent::Fallback => {
                *self = Self::default();
                Some(self.files())
            }
            ScanEvent::Started(_) | ScanEvent::DiscoveryFinished => Some(self.files()),
            ScanEvent::FileFound => {
                self.found = self.found.saturating_add(1);
                Some(self.files())
            }
            ScanEvent::Observed(observation) if observation.has_known_file_size() => {
                self.sized = self.sized.saturating_add(1);
                Some(self.files())
            }
            _ => None,
        }
    }

    pub fn files(&self) -> LoadingProgress {
        LoadingProgress {
            kind: LoadingKind::Files,
            completed: self.sized,
            total: Some(self.found.max(self.sized)),
        }
    }
}

pub(crate) fn animation_icon(frame: usize, unicode: bool) -> &'static str {
    let icons = if unicode {
        [
            "►···",
            "● ··",
            "·► ·",
            "··● ",
            "···◄",
            "·· ●",
            "· ◄·",
            " ●··",
        ]
    } else {
        [
            ">...", "> ..", ".> .", "..> ", "...<", ".. <", ". <.", " <..",
        ]
    };
    icons[frame % icons.len()]
}

/// Render one bounded animation frame for CLI and TUI progress surfaces.
pub fn progress_line(progress: LoadingProgress, frame: usize, unicode: bool) -> String {
    if progress.kind == LoadingKind::SavingIndex {
        return format!(
            "Saving index | {} observed  {}",
            progress.completed,
            animation_icon(frame, unicode)
        );
    }
    let total = progress
        .total
        .map_or_else(|| "?".to_owned(), |total| total.to_string());
    let bar = if matches!(
        progress.kind,
        LoadingKind::Files | LoadingKind::RecheckingFiles
    ) {
        progress
            .total
            .map(|found| {
                let filled = if found == 0 {
                    0
                } else {
                    ((u128::from(progress.completed.min(found)) * 10) / u128::from(found)) as usize
                };
                format!(
                    " [{}{}] sized/found",
                    "#".repeat(filled),
                    ".".repeat(10 - filled)
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    format!(
        "{} {}/{}{}  {}",
        progress.kind.label(),
        progress.completed,
        total,
        bar,
        animation_icon(frame, unicode)
    )
}

/// Keep the count visible when possible and never exceed the available cells.
pub fn progress_line_for_width(
    progress: LoadingProgress,
    frame: usize,
    unicode: bool,
    width: usize,
) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let full = progress_line(progress, frame, unicode);
    if full.width() <= width {
        return full;
    }
    if progress.kind == LoadingKind::SavingIndex {
        let short = format!("Saving | {} observed", progress.completed);
        if short.width() <= width {
            return short;
        }
        return short
            .graphemes(true)
            .scan(0, |used, grapheme| {
                *used += grapheme.width();
                (*used <= width).then_some(grapheme)
            })
            .collect();
    }
    let label = match progress.kind {
        LoadingKind::Files => "Scanning",
        LoadingKind::RecheckingFiles => "Rechecking",
        LoadingKind::SavingIndex => unreachable!("handled above"),
        LoadingKind::Mft => "MFT",
        LoadingKind::LocalIndex | LoadingKind::RemoteIndex => "Loading",
        LoadingKind::RemoteIndexBytes => "Downloading bytes",
        LoadingKind::IndexMigration => "Copying",
        LoadingKind::LocalMftRoot
        | LoadingKind::LocalMftDirectory
        | LoadingKind::RemoteMftRoot
        | LoadingKind::RemoteMftDirectory => "MFT loading",
    };
    let total = progress
        .total
        .map_or_else(|| "?".to_owned(), |total| total.to_string());
    let count = format!("{}/{total}", progress.completed);
    let short = format!("{label} {count}  {}", animation_icon(frame, unicode));
    if short.width() <= width {
        return short;
    }
    let plain = format!("{label} {count}");
    if plain.width() <= width {
        return plain;
    }
    if count.width() <= width {
        return count;
    }
    let mut used = 0;
    count
        .graphemes(true)
        .take_while(|grapheme| {
            let next = used + grapheme.width();
            if next > width {
                return false;
            }
            used = next;
            true
        })
        .collect()
}

#[cfg(test)]
mod saving_tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn saving_animation_reports_observed_entries_without_commit_percentage() {
        let progress = LoadingProgress {
            kind: LoadingKind::SavingIndex,
            completed: 42,
            total: None,
        };
        let first = progress_line(progress, 0, true);
        assert!(first.contains("Saving index | 42 observed"));
        assert!(!first.contains("42/?"));
        assert_ne!(first, progress_line(progress, 1, true));
        for width in 0..40 {
            assert!(progress_line_for_width(progress, 0, true, width).width() <= width);
        }
    }
}

/// Implemented by every producer that can report work in progress.
pub trait LoadingSource: Send + Sync {
    fn progress(&self) -> LoadingProgress;
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Receives progress without tying a producer to a particular terminal or UI.
pub trait LoadingReporter: Send + Sync {
    /// Whether the consumer has requested cancellation.
    fn is_cancelled(&self) -> bool {
        false
    }
    /// Change phase and absolute progress when a source changes its units.
    fn set_progress(&self, _progress: LoadingProgress) {}
    /// Set the number of items expected from the selected source, when known.
    /// Sources that cannot know a total may leave it unset.
    fn set_total(&self, _total: u64) {}
    fn advance(&self, count: u64);
    fn finish(&self);
}

/// Reports an absolute phase/count when a producer cannot provide increments.
pub trait LoadingProgressReporter: LoadingReporter {
    fn report(&self, progress: LoadingProgress);
}

/// A source can load a snapshot and optionally emit provisional snapshots.
pub trait SnapshotSource: Send {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(crate::snapshot::Snapshot) -> std::ops::ControlFlow<()>,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>>;

    /// Publish a provisional snapshot, or `None` when it must be discarded.
    /// Sources that retry generations override this to signal each reset.
    fn load_with_invalidation(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(Option<crate::snapshot::Snapshot>) -> std::ops::ControlFlow<()>,
    ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let result = self.load(progress, &mut |snapshot| publish(Some(snapshot)));
        if result.is_err() {
            let _ = publish(None);
        }
        result
    }
}

/// A small progress source shared with a worker thread.
pub struct LoadingTracker {
    state: Mutex<LoadingProgress>,
    cancelled: Option<Arc<AtomicBool>>,
}
impl LoadingTracker {
    pub fn new(kind: LoadingKind) -> Self {
        Self {
            state: Mutex::new(LoadingProgress {
                kind,
                completed: 0,
                total: None,
            }),
            cancelled: None,
        }
    }
    pub fn with_cancellation(kind: LoadingKind, cancelled: Arc<AtomicBool>) -> Self {
        let mut tracker = Self::new(kind);
        tracker.cancelled = Some(cancelled);
        tracker
    }
    pub fn advance(&self, count: u64) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.completed = state.completed.saturating_add(count);
    }
    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.completed = 0;
        state.total = None;
    }
    pub fn update(&self, kind: LoadingKind, completed: u64, total: Option<u64>) {
        *self.state.lock().unwrap_or_else(|error| error.into_inner()) = LoadingProgress {
            kind,
            completed,
            total,
        };
    }
    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.total = Some(state.completed);
    }
}
impl LoadingSource for LoadingTracker {
    fn progress(&self) -> LoadingProgress {
        *self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled
            .as_ref()
            .is_some_and(|value| value.load(Ordering::Acquire))
    }
}

impl LoadingReporter for LoadingTracker {
    fn is_cancelled(&self) -> bool {
        self.cancelled
            .as_ref()
            .is_some_and(|value| value.load(Ordering::Acquire))
    }
    fn set_progress(&self, progress: LoadingProgress) {
        self.update(progress.kind, progress.completed, progress.total);
    }

    fn set_total(&self, total: u64) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.total = Some(total);
    }

    fn advance(&self, count: u64) {
        Self::advance(self, count);
    }
    fn finish(&self) {
        Self::finish(self);
    }
}

impl LoadingProgressReporter for LoadingTracker {
    fn report(&self, progress: LoadingProgress) {
        self.update(progress.kind, progress.completed, progress.total);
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
                    // The animation is capped at ten frames per second. A
                    // matching status sample keeps short byte-progress phases
                    // visible without increasing map materialization frequency.
                    let mut data_gate = TimedGate::new(Duration::from_millis(100), start);
                    let mut view = source.progress();
                    let mut frame = 0usize;
                    let mut shown = false;
                    loop {
                        if source.is_cancelled() {
                            break;
                        }
                        let now = Instant::now();
                        data_gate.changed();
                        if data_gate.take_ready(now) {
                            view = source.progress();
                        }
                        if now.duration_since(start) >= Duration::from_millis(150) {
                            let _guard = terminal_output_guard();
                            let mut stderr = io::stderr().lock();
                            // Reserve the final column: some terminals wrap as
                            // soon as it is filled, leaving an uncleared row.
                            let width = crossterm::terminal::size()
                                .map(|(columns, _)| usize::from(columns).saturating_sub(1))
                                .unwrap_or(79);
                            let line = progress_line_for_width(view, frame, unicode, width);
                            let _ = write!(stderr, "\r\x1b[2K{line}");
                            let _ = stderr.flush();
                            shown = true;
                            frame += 1;
                        }
                        if stopped.recv_timeout(Duration::from_millis(100)).is_ok() {
                            break;
                        }
                    }
                    if shown {
                        let _guard = terminal_output_guard();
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
    fn source_failure_invalidates_provisional_output() {
        struct Failing;
        impl SnapshotSource for Failing {
            fn load(
                &mut self,
                _: &dyn LoadingReporter,
                _: &mut dyn FnMut(crate::snapshot::Snapshot) -> std::ops::ControlFlow<()>,
            ) -> Result<crate::snapshot::Snapshot, Box<dyn std::error::Error + Send + Sync>>
            {
                Err(std::io::Error::other("failed source").into())
            }
        }
        let tracker = LoadingTracker::new(LoadingKind::LocalIndex);
        let mut invalidations = 0;
        let result = Failing.load_with_invalidation(&tracker, &mut |snapshot| {
            assert!(snapshot.is_none());
            invalidations += 1;
            std::ops::ControlFlow::Continue(())
        });
        assert!(result.is_err());
        assert_eq!(invalidations, 1);
    }

    #[test]
    fn narrow_progress_keeps_counts_and_full_width_keeps_the_phase() {
        let progress = LoadingProgress {
            kind: LoadingKind::Files,
            completed: 42,
            total: Some(123),
        };
        let full = progress_line_for_width(progress, 0, true, 80);
        assert!(full.contains("Scanning files 42/123"));
        let narrow = progress_line_for_width(progress, 0, true, 24);
        assert!(narrow.contains("Scanning 42/123"));
        assert!(unicode_width::UnicodeWidthStr::width(narrow.as_str()) <= 24);
        assert_ne!(narrow, progress_line_for_width(progress, 1, true, 24));
    }

    #[test]
    fn progress_fits_even_extremely_narrow_rows() {
        use unicode_width::UnicodeWidthStr;
        for unicode in [false, true] {
            for width in 0..80 {
                let progress = LoadingProgress {
                    kind: LoadingKind::Files,
                    completed: u64::MAX,
                    total: Some(u64::MAX),
                };
                let line = progress_line_for_width(progress, 3, unicode, width);
                assert!(line.width() <= width, "{width}: {line:?}");
                assert!(!line.contains(['\r', '\n']));
            }
        }
        let progress = LoadingProgress {
            kind: LoadingKind::Files,
            completed: 42,
            total: Some(123),
        };
        assert_eq!(progress_line_for_width(progress, 0, true, 6), "42/123");
    }

    #[test]
    fn migration_progress_shows_pages_on_wide_and_narrow_terminals() {
        let progress = LoadingProgress {
            kind: LoadingKind::IndexMigration,
            completed: 64,
            total: Some(128),
        };
        assert!(progress_line_for_width(progress, 0, true, 80).contains("Copying index 64/128"));
        assert!(progress_line_for_width(progress, 0, true, 19).contains("Copying 64/128"));
    }

    #[test]
    fn scan_counts_separate_mft_records_files_and_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, b"data").unwrap();
        let observation = crate::scan::observe_file(&file).unwrap().0;
        let mut counts = ScanCounts::default();
        let records = counts
            .observe(&crate::scan::ScanEvent::MftProgress {
                processed: 20,
                total: 100,
                verifying: false,
            })
            .unwrap();
        assert_eq!(
            (records.kind, records.completed, records.total),
            (LoadingKind::Mft, 20, Some(100))
        );
        let found = counts.observe(&crate::scan::ScanEvent::FileFound).unwrap();
        assert_eq!(
            (found.kind, found.completed, found.total),
            (LoadingKind::Files, 0, Some(1))
        );
        let mut incomplete = observation.clone();
        incomplete.bytes.apparent = crate::snapshot::Bytes::Unknown;
        assert!(
            counts
                .observe(&crate::scan::ScanEvent::Observed(&incomplete))
                .is_none()
        );
        assert_eq!(
            (counts.files().completed, counts.files().total),
            (0, Some(1))
        );
        let sized = counts
            .observe(&crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
        assert_eq!((sized.completed, sized.total), (1, Some(1)));
        let reset = counts.observe(&crate::scan::ScanEvent::Fallback).unwrap();
        assert_eq!((reset.completed, reset.total), (0, Some(0)));
    }

    #[test]
    fn older_progress_messages_decode_without_loading_counts() {
        let progress = crate::api::Progress {
            root: std::env::temp_dir(),
            phase: crate::api::RefreshPhase::Scanning,
            observed: 2,
            issues: 0,
            message: None,
            loading: None,
        };
        let old = serde_json::to_value(&progress).unwrap();
        assert!(old.get("loading").is_none());
        assert_eq!(
            serde_json::from_value::<crate::api::Progress>(old).unwrap(),
            progress
        );
        let current = crate::api::Progress {
            loading: Some(LoadingProgress {
                kind: LoadingKind::Files,
                completed: 1,
                total: Some(2),
            }),
            ..progress
        };
        assert_eq!(
            serde_json::from_str::<crate::api::Progress>(&serde_json::to_string(&current).unwrap())
                .unwrap(),
            current
        );
    }

    #[test]
    fn concurrent_phase_changes_produce_consistent_progress_snapshots() {
        let tracker = Arc::new(LoadingTracker::new(LoadingKind::Files));
        tracker.update(LoadingKind::Files, 10, Some(20));
        std::thread::scope(|scope| {
            let writer = tracker.clone();
            scope.spawn(move || {
                for _ in 0..2_000 {
                    writer.update(LoadingKind::Mft, 30, Some(40));
                    writer.update(LoadingKind::Files, 10, Some(20));
                }
            });
            for _ in 0..2_000 {
                assert!(matches!(
                    tracker.progress(),
                    LoadingProgress {
                        kind: LoadingKind::Files,
                        completed: 10,
                        total: Some(20)
                    } | LoadingProgress {
                        kind: LoadingKind::Mft,
                        completed: 30,
                        total: Some(40)
                    }
                ));
            }
        });
    }

    #[test]
    fn maximum_total_is_distinct_from_unknown_and_counters_saturate() {
        let tracker = LoadingTracker::new(LoadingKind::Files);
        tracker.update(LoadingKind::Files, u64::MAX, Some(u64::MAX));
        tracker.advance(1);
        assert_eq!(tracker.progress().completed, u64::MAX);
        assert_eq!(tracker.progress().total, Some(u64::MAX));
        tracker.reset();
        assert_eq!(tracker.progress().total, None);
    }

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

    #[test]
    fn animation_shows_the_phase_and_progress_in_both_glyph_modes() {
        let progress = LoadingProgress {
            kind: LoadingKind::Mft,
            completed: 12,
            total: Some(100),
        };
        let first = progress_line(progress, 0, true);
        let second = progress_line(progress, 1, true);
        assert!(first.contains("Scanning MFT 12/100"));
        assert_ne!(first, second);
        assert!(progress_line(progress, 0, false).is_ascii());
        let files = progress_line(
            LoadingProgress {
                kind: LoadingKind::Files,
                completed: 3,
                total: Some(6),
            },
            0,
            false,
        );
        assert!(files.contains("3/6 [#####.....] sized/found"));
        assert!(
            progress_line(
                LoadingProgress {
                    total: None,
                    ..progress
                },
                0,
                false
            )
            .contains("12/?")
        );
        let remote_root = LoadingProgress {
            kind: LoadingKind::RemoteMftRoot,
            completed: 12,
            total: None,
        };
        assert!(
            progress_line(remote_root, 0, true).contains("Checking server MFT root entries 12/?")
        );
    }

    #[test]
    fn animation_moves_in_both_directions_and_loops() {
        use unicode_width::UnicodeWidthStr;
        assert!(animation_icon(0, true).contains('►'));
        assert!(animation_icon(4, true).contains('◄'));
        assert!(animation_icon(0, false).contains('>'));
        assert!(animation_icon(4, false).contains('<'));
        assert_eq!(animation_icon(0, true), animation_icon(8, true));
        assert_eq!(animation_icon(0, false), animation_icon(8, false));
        for frame in 0..8 {
            assert_eq!(animation_icon(frame, true).width(), 4);
            assert_eq!(animation_icon(frame, false).width(), 4);
        }
    }
}
