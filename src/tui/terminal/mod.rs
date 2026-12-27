mod input;
mod paged;

pub use paged::{INDEXED_MAP_PAGE_SIZE, run_indexed_directory, run_indexed_directory_appearance};

use input::MapInput;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, IsTerminal},
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(unix)]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{
    cursor::{Hide, Show},
    event::{DisableMouseCapture, EnableMouseCapture, Event},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect, widgets::Paragraph};

use super::{
    FrameError, FrameSource, MapApp, Options, Outcome, TerminalMapSource,
    cleanup::{Candidates, RemoteCandidates, Review, toggle_mark, toggle_path},
    cleanup_job::CleanupJob as Job,
    config::ConfigView,
    file_editor,
    file_target::FileTarget,
    input::{Action, Context, Input, KeyboardShortcutTextColorized, ShortcutHelp},
    live::{LiveFeed, LiveView},
    local_scan::{LocalScanAuthority, LocalScanFeed, LocalScanView, RemoteRefreshProbe},
    native_open,
    paged_live::{self, PagedFeed, PagedView},
    search::SearchPane,
    terminal_metrics as metrics,
    tree::remote::{DirectoryFetch, DirectoryResult, SearchFetch, SearchResult},
    volumes::VolumeView,
    widgets::RootHistory,
};
use crate::{
    api::Client,
    cleanup::{CleanupMode, CleanupSelection, FilesystemMark},
    config::{Config, Scope},
    flow::{InputFlowThrottle, TimedGate},
    index::Revision,
    operation_metrics::measured,
    palette::TerminalPalette,
    query::{self, Query, View},
    snapshot::Snapshot,
    telemetry::{self, KeyValue},
};

const DEFAULT_FPS: NonZeroU16 = NonZeroU16::new(20).unwrap();
const BACKGROUND_POLL: Duration = Duration::from_millis(16);

#[cfg(test)]
mod tests;

mod paged_recovery;
mod saved_sources;
mod selection_proof;
mod source_proofs;
mod type_marks;
#[allow(dead_code, reason = "Replay is not yet connected to cleanup review")]
mod type_replay;

#[cfg(test)]
#[derive(Default)]
struct TestSummaryJob {
    rejected: AtomicBool,
    closed: std::sync::atomic::AtomicUsize,
}
#[cfg(test)]
type TestHostStageProbe = Arc<dyn Fn(bool, Arc<TestSummaryJob>) + Send + Sync>;
#[cfg(test)]
type TestExecutionProbe = Arc<dyn Fn(Option<usize>) + Send + Sync>;
#[cfg(test)]
type TestDockerRemove =
    Box<dyn FnMut(&crate::docker::DockerObjectRef) -> crate::cleanup::CleanupOutcome + Send>;

#[cfg(test)]
struct TestUiPause {
    requested: Arc<AtomicBool>,
    entered: std::sync::mpsc::SyncSender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[derive(Default)]
struct Workspace {
    popup: Option<super::popup_box::PopupBox>,
    pending_review: Option<Option<CleanupMode>>,
    pending_config_delete: bool,
    client: Option<Client>,
    feed: Option<LiveFeed>,
    initial_preview_feed: bool,
    initial_local_directory: Option<crate::api::LocalDirectory>,
    local_index: Option<crate::api::LocalIndex>,
    local_scan: Option<LocalScanFeed>,
    local_fallback_reason: Option<&'static str>,
    local_provider: Option<&'static str>,
    force_follow_root: Option<PathBuf>,
    local_after_scan: bool,
    local_scan_authority: Option<LocalScanAuthority>,
    paged: Option<PagedFeed>,
    retired_paged: Option<RetiredPaged>,
    // The temporary database must outlive both its feed and any retiring feed.
    local_preview: Option<Arc<crate::index::preview::PreviewDirectory>>,
    paged_view: PagedView,
    displayed_page: Option<Arc<paged_live::PagedSnapshot>>,
    page_loading: bool,
    pending_page: Option<crate::api::DirectoryRequest>,
    page_history: super::PagedHistory,
    history_changes: Vec<super::paged_projection::IdentityChange>,
    page_transition: Option<PageTransition>,
    page_seek: Option<PageSeek>,
    refresh_probe: Option<RefreshProbeJob>,
    refresh_page: Option<RefreshPage>,
    refresh_blocked: Option<super::paged_refresh::PagedRefresh>,
    search_seek: Option<SearchSeek>,
    source_jump: Option<SourceJump>,
    saved_sources: saved_sources::SavedSources,
    source_roots: Vec<PathBuf>,
    source_roots_job: Option<Job<Result<Vec<PathBuf>, String>>>,
    source_roots_requested: bool,
    source_roots_retry_at: Option<Instant>,
    unresolved_sources: HashSet<PathBuf>,
    search: Option<SearchPane>,
    search_open: bool,
    starts_in_search: bool,
    local: bool,
    local_file_root: Option<PathBuf>,
    trusted_cleanup_roots: Vec<crate::cleanup::NativeCleanupRoot>,
    reconcile: Option<Client>,
    selection: CleanupSelection,
    // Only entry identities captured at the displayed watermark can be fed
    // to ordered replay. Other marks stay visible but cannot enter review.
    mark_evidence: HashMap<PathBuf, (Revision, crate::snapshot::Entry)>,
    quarantined_marks: QuarantinedMarks,
    quarantine_all_marks: bool,
    selection_display_stamp: Option<SelectionDisplayStamp>,
    #[cfg(test)]
    review_attempts: usize,
    #[cfg(test)]
    native_action_attempts: usize,
    #[cfg(test)]
    native_authorized_attempts: usize,
    #[cfg(test)]
    native_dry_run: bool,
    #[cfg(test)]
    selection_jobs_running: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    ranked_jobs_running: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    summary_result_probe: Option<Arc<dyn Fn(Arc<TestSummaryJob>) + Send + Sync>>,
    #[cfg(test)]
    summary_stage_probe: Option<TestHostStageProbe>,
    #[cfg(test)]
    test_hold_summary_start: Arc<AtomicBool>,
    #[cfg(test)]
    multi_execution_probe: Option<TestExecutionProbe>,
    #[cfg(test)]
    multi_docker_remove: Option<TestDockerRemove>,
    #[cfg(test)]
    multi_invalidator_fired: Arc<AtomicBool>,
    #[cfg(test)]
    test_block_type_mark: Arc<AtomicBool>,
    #[cfg(test)]
    multi_ui_pause: Option<TestUiPause>,
    interest_blocked: bool,
    degraded_source: Option<PathBuf>,
    degraded_generation: Option<u64>,
    unresolved_types: Option<UnresolvedTypes>,
    flags_changed: bool,
    file_message: Option<String>,
    edit_refresh: Option<Job<EditRefresh>>,
    desktop_open: Option<Job<io::Result<()>>>,
    candidates: Option<Candidates>,
    remote_candidates: Option<RemoteCandidates>,
    candidates_open: bool,
    volume_open: bool,
    volume: Option<VolumeView>,
    volume_job: Option<Job<Vec<String>>>,
    review: Option<Review>,
    search_source: Option<(Revision, Arc<Snapshot>)>,
    search_revision: Option<Revision>,
    maps: HashMap<PathBuf, RootHistory>,
    tree_requests: VecDeque<DirectoryFetch>,
    tree_page: Option<Job<(DirectoryFetch, Result<DirectoryResult, TreeWorkError>)>>,
    tree_search: Option<TreeSearchJob>,
    tree_rebuild_after: Option<Revision>,
    type_marks: type_marks::TypeMarks,
    type_worker: Option<crate::file_type::RankedTypeWorker>,
    type_pending: Option<TypePending>,
    type_cursors: Option<(Option<crate::api::TypeKey>, Option<crate::api::TypeKey>)>,
    type_failed: Option<TypeLoadKey>,
    type_retry: Option<TypeLoadKey>,
    indexed_capture: Option<IndexedCapture>,
    multi_capture: Option<MultiCapture>,
    proof_admission: source_proofs::ProofAdmission,
    type_proof_admission: source_proofs::ProofAdmission,
    indexed_review: Option<IndexedModal>,
    selection_generation: u64,
    summary_job: Option<SummaryJob>,
    summary_source_admission: source_proofs::ProofAdmission,
    summary_type_admission: source_proofs::ProofAdmission,
    summary_failed: Option<(SelectionKey, u64)>,
    summary_retry_at: Option<Instant>,
    invalidated_page_ids: HashSet<crate::snapshot::EntryId>,
    invalidated_group_selection: Option<(
        crate::map::TileId,
        Vec<crate::snapshot::EntryId>,
        crate::snapshot::EntryId,
    )>,
    gap_barrier: Option<(Revision, u64)>,
    #[cfg(test)]
    observed_path: Option<PathBuf>,
    #[cfg(test)]
    observer: Option<std::sync::mpsc::Sender<LoopObservation>>,
    #[cfg(test)]
    observer_last: Arc<std::sync::Mutex<Option<LoopObservation>>>,
    #[cfg(test)]
    after_flag: Option<(
        std::sync::mpsc::SyncSender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
    #[cfg(test)]
    before_multi_handoff: Option<TestMultiHandoff>,
    #[cfg(test)]
    before_summary_install: Option<TestSummaryInstall>,
    #[cfg(test)]
    after_summary_install: Option<TestSummaryInstall>,
    #[cfg(test)]
    summary_install_blocked: bool,
    #[cfg(test)]
    summary_draw_cleared: bool,
    #[cfg(test)]
    multi_handoff_blocked: bool,
    #[cfg(test)]
    multi_union_starts: usize,
}

fn local_status_line(
    scan: Option<&LocalScanView>,
    provider: Option<&'static str>,
    fallback: Option<&'static str>,
    message: Option<&str>,
    frame: usize,
    glyphs: crate::map::Glyphs,
) -> Option<String> {
    if let Some(problem) = scan.and_then(|scan| scan.problem.as_ref()) {
        return Some(format!("Scan: {problem}"));
    }
    if let Some(scan) = scan.filter(|scan| scan.active) {
        let progress =
            crate::loading::progress_line(scan.progress, frame, glyphs == crate::map::Glyphs::Utf8);
        return Some(match (scan.provider, scan.fallback_reason) {
            (Some(provider), Some(reason)) => {
                format!("{progress} | {provider}; MFT fallback: {reason}")
            }
            (Some(provider), None) => format!("{progress} | {provider}"),
            (None, Some(reason)) => format!("{progress} | MFT fallback: {reason}"),
            (None, None) => progress,
        });
    }
    if let Some(message) = message {
        return Some(crate::map::escape_label(message.as_ref(), glyphs));
    }
    match (provider, fallback) {
        (Some(provider), Some(reason)) => {
            Some(format!("Scanner: {provider}; MFT fallback: {reason}"))
        }
        (Some(provider), None) => Some(format!("Scanner: {provider}")),
        (None, Some(reason)) => Some(format!("NTFS MFT fallback: {reason}")),
        (None, None) => None,
    }
}

/// A previous feed stops off the input thread. Retain its join handle until
/// it finishes, including at workspace shutdown, so its index requests cannot
/// outlive resources owned by the session.
struct RetiredPaged(Option<std::thread::JoinHandle<()>>);

struct UnresolvedTypes {
    rows: Vec<super::types::UnresolvedTypeMark>,
    selected: usize,
    horizontal: u16,
    message: Option<String>,
    input: Input,
    help: ShortcutHelp,
    displayed: Option<UnresolvedTarget>,
}

#[derive(Clone)]
enum UnresolvedTarget {
    Filesystem(PathBuf),
    Type(super::types::UnresolvedTypeMark),
}

// Changes to the quarantined set invalidate the displayed mark summary. The
// generation avoids walking the snapshot again on every otherwise idle redraw.
#[derive(Default)]
struct QuarantinedMarks {
    paths: HashSet<PathBuf>,
    generation: u64,
}

impl std::ops::Deref for QuarantinedMarks {
    type Target = HashSet<PathBuf>;

    fn deref(&self) -> &Self::Target {
        &self.paths
    }
}

impl QuarantinedMarks {
    fn changed(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    fn insert(&mut self, path: PathBuf) -> bool {
        let changed = self.paths.insert(path);
        if changed {
            self.changed();
        }
        changed
    }

    fn remove<Q>(&mut self, path: &Q) -> bool
    where
        PathBuf: std::borrow::Borrow<Q>,
        Q: ?Sized + std::hash::Hash + Eq,
    {
        let changed = self.paths.remove(path);
        if changed {
            self.changed();
        }
        changed
    }

    fn retain(&mut self, keep: impl FnMut(&PathBuf) -> bool) {
        let before = self.paths.len();
        self.paths.retain(keep);
        if self.paths.len() != before {
            self.changed();
        }
    }

    fn clear(&mut self) {
        if !self.paths.is_empty() {
            self.paths.clear();
            self.changed();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionDisplayStamp {
    quarantine_generation: u64,
    quarantine_all: bool,
    type_generation: u64,
    unresolved_types: usize,
}

fn unresolved_selection_count<R: FrameSource>(workspace: &Workspace, map: &MapApp<'_, R>) -> usize {
    if workspace.degraded_source.is_some()
        || workspace.gap_barrier.is_some()
        || workspace.quarantine_all_marks
    {
        workspace
            .selection
            .filesystem()
            .len()
            .saturating_add(workspace.type_marks.len())
    } else {
        workspace
            .selection
            .filesystem()
            .iter()
            .filter(|mark| workspace.quarantined_marks.contains(mark.path()))
            .count()
            .saturating_add(map.type_recovery.unresolved_count())
    }
}

fn refresh_selection_display<R: FrameSource>(
    workspace: &mut Workspace,
    map: &mut MapApp<'_, R>,
) -> bool {
    let stamp = SelectionDisplayStamp {
        quarantine_generation: workspace.quarantined_marks.generation,
        quarantine_all: workspace.quarantine_all_marks
            || workspace.degraded_source.is_some()
            || workspace.gap_barrier.is_some(),
        type_generation: workspace.type_marks.generation(),
        unresolved_types: map.type_recovery.unresolved_count(),
    };
    if !workspace.flags_changed
        && !map.flags_dirty
        && stamp.quarantine_generation != u64::MAX
        && workspace.selection_display_stamp == Some(stamp)
    {
        return false;
    }
    workspace.selection_display_stamp = Some(stamp);
    let unresolved = unresolved_selection_count(workspace, map);
    if unresolved > 0 {
        map.untrusted_selection(
            &workspace.selection,
            workspace.type_marks.len(),
            unresolved,
            &workspace.quarantined_marks,
            stamp.quarantine_all,
        );
        workspace.summary_job = None;
    } else if map.remote_tree.is_some() {
        map.pending_remote_selection(&workspace.selection, workspace.type_marks.len());
        workspace.summary_job = None;
    } else {
        map.sync_selection(&workspace.selection);
    }
    true
}

fn unmark_unresolved<R: FrameSource>(
    workspace: &mut Workspace,
    map: &mut MapApp<'_, R>,
    view: &mut UnresolvedTypes,
) {
    let removed = match view.displayed.clone() {
        Some(UnresolvedTarget::Filesystem(path)) => {
            if !workspace
                .selection
                .filesystem()
                .iter()
                .any(|mark| mark.path() == path)
            {
                return;
            }
            workspace
                .selection
                .unflag(&crate::cleanup::CleanupTarget::Filesystem(path.clone()));
            workspace.mark_evidence.remove(&path);
            workspace.quarantined_marks.remove(&path);
            if workspace.selection.filesystem().is_empty() {
                workspace.quarantine_all_marks = false;
            }
            true
        }
        Some(UnresolvedTarget::Type(row)) => {
            if !map.type_recovery.contains_unresolved(&row) {
                return;
            }
            let duplicates = map
                .type_recovery
                .marked_scopes()
                .filter(|(source, browse, key)| {
                    *source == row.source() && *browse == row.browse() && *key == &row.key
                })
                .count();
            let result = if duplicates <= 1 {
                workspace
                    .type_marks
                    .forget(row.source(), row.browse(), &row.key)
            } else {
                Ok(())
            };
            if let Err(error) = result {
                view.message = Some(format!("Could not remove mark: {error}"));
                return;
            }
            if !map.type_recovery.remove_unresolved(&row) {
                return;
            }
            if let Some(index) = view.rows.iter().position(|candidate| candidate == &row) {
                view.rows.remove(index);
            }
            true
        }
        None => false,
    };
    if removed {
        workspace.flags_changed = true;
        workspace.selection_generation = workspace.selection_generation.wrapping_add(1);
        workspace.summary_job = None;
        view.message = None;
        view.displayed = None;
    }
}

fn draw_unresolved_types(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    view: &mut UnresolvedTypes,
    selection: &CleanupSelection,
    glyphs: super::Glyphs,
) {
    let header = Rect::new(area.x, area.y, area.width, area.height.min(1));
    view.displayed = None;
    frame.render_widget(
        Paragraph::new("Path marks and unavailable type marks"),
        header,
    );
    if area.height < 2 {
        return;
    }
    let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
    let footer_text = if area.height < 3 || area.width < 4 {
        "Resize to manage marks  Esc Back".to_owned()
    } else {
        format!(
            "{} Unmark  {} Select  Left/Right Scroll  {} Back  ? Help",
            view.input
                .key_label(Context::UnresolvedTypes, Action::ToggleMark),
            view.input
                .key_label(Context::UnresolvedTypes, Action::Move(super::Direction::Up)),
            view.input
                .key_label(Context::UnresolvedTypes, Action::Escape)
        )
    };
    let footer_line = if let Some(message) = &view.message {
        ratatui::text::Line::raw(message.clone())
    } else {
        footer_text.colorize_shortcuts(
            &view.input,
            Context::UnresolvedTypes,
            ratatui::style::Style::default().fg(ratatui::style::Color::Cyan),
        )
    };
    frame.render_widget(Paragraph::new(footer_line), footer);
    let height = area.height.saturating_sub(2);
    if height == 0 {
        return;
    }
    let list = Rect::new(area.x, area.y + 1, area.width, height);
    let total = selection.filesystem().len().saturating_add(view.rows.len());
    view.selected = view.selected.min(total.saturating_sub(1));
    let start = view
        .selected
        .saturating_sub(usize::from(height).saturating_sub(1));
    if total == 0 {
        frame.render_widget(Paragraph::new("No marks to manage"), list);
        return;
    }
    for (line, index) in (start..total).take(usize::from(height)).enumerate() {
        let y = list.y + line as u16;
        let marker = Rect::new(list.x, y, list.width.min(2), 1);
        frame.render_widget(
            Paragraph::new(if index == view.selected { "> " } else { "  " }),
            marker,
        );
        if list.width <= 2 {
            continue;
        }
        let text_area = Rect::new(list.x + 2, y, list.width - 2, 1);
        let (text, target) = if let Some(mark) = selection.filesystem().get(index) {
            (
                format!(
                    "Path  {}  [{}]",
                    crate::map::escape_label(mark.path().as_os_str(), glyphs),
                    crate::map::escape_label(mark.source_root().as_os_str(), glyphs)
                ),
                UnresolvedTarget::Filesystem(mark.path().to_path_buf()),
            )
        } else {
            let row = &view.rows[index - selection.filesystem().len()];
            let kind = match &row.key {
                crate::file_type::TypeKey::NoExtension => "(no extension)".to_owned(),
                crate::file_type::TypeKey::Extension(value) => {
                    format!(".{}", crate::map::escape_label(value, glyphs))
                }
            };
            let (source_id, browse_id) = row.identities();
            let identity = |id: Option<crate::snapshot::ObjectId>| {
                id.map_or_else(
                    || "?".to_owned(),
                    |id| format!("{:x}:{:x}", id.volume, id.file),
                )
            };
            let text = format!(
                "Type {}  {}  [{}]  scope {} / {}",
                kind,
                crate::map::escape_label(row.browse().as_os_str(), glyphs),
                crate::map::escape_label(row.source().as_os_str(), glyphs),
                identity(source_id),
                identity(browse_id)
            );
            (text, UnresolvedTarget::Type(row.clone()))
        };
        if index == view.selected {
            view.displayed = Some(target);
        }
        frame.render_widget(Paragraph::new(text).scroll((0, view.horizontal)), text_area);
    }
}

impl Drop for RetiredPaged {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
type TestSummaryInstall = (
    std::sync::mpsc::SyncSender<(
        tokio::sync::watch::Sender<PagedView>,
        Arc<super::paged_proof::PagedProofGate>,
    )>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(test)]
type TestMultiHandoff = (
    std::sync::mpsc::SyncSender<(
        tokio::sync::watch::Sender<PagedView>,
        Arc<super::paged_proof::PagedProofGate>,
    )>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct LoopObservation {
    local_enabled: bool,
    local_preview: bool,
    local_scan_problem: Option<String>,
    processed_inputs: u64,
    source_root_count: usize,
    retired_paged_busy: bool,
    unresolved_types_open: bool,
    unresolved_types_help_open: bool,
    unresolved_types_selected: Option<usize>,
    unresolved_types_displayed: bool,
    revision: Option<Revision>,
    observed: Option<Revision>,
    directory: Option<PathBuf>,
    browse_root: Option<PathBuf>,
    active: Option<PathBuf>,
    selected_tile: String,
    selected_tile_id: Option<crate::map::TileId>,
    group_open: bool,
    visible_tiles: String,
    snapshot_children: String,
    marks: usize,
    preview_tree_marks: usize,
    tracked: usize,
    quarantined: usize,
    flags_changed: bool,
    interest_blocked: bool,
    quarantine_all: bool,
    source_jump_pending: bool,
    history_forward: bool,
    capture_open: bool,
    capture_phase: Option<String>,
    review_source_admission_busy: bool,
    summary_source_admission_busy: bool,
    review_open: bool,
    review_attempts: usize,
    native_action_attempts: usize,
    native_authorized_attempts: usize,
    trusted_roots_count: usize,
    page_loading: bool,
    degraded: bool,
    help_open: bool,
    remote_tree_ready: bool,
    paged_phase: Option<&'static str>,
    paged_connected: bool,
    paged_refreshing: bool,
    paged_problem: Option<String>,
    paged_gap: String,
    paged_pending: String,
    paged_frame: String,
    viewport_scale_bits: Option<u64>,
    search_open: bool,
    review_targets: Option<u64>,
    selection_counts: Option<String>,
    selection_apparent: Option<String>,
    summary_active: bool,
    summary_phase: Option<&'static str>,
    types_ready: bool,
    type_mark_feed_ready: bool,
    type_pending: bool,
    input_context: Option<String>,
    types_marked: usize,
    unresolved_types: usize,
    retained_types: usize,
    type_mark_revisions: Vec<Option<Revision>>,
    review_reasons: Vec<String>,
    review_docker: Option<u64>,
    multi_handoff_blocked: bool,
    summary_install_blocked: bool,
    summary_draw_cleared: bool,
    multi_union_starts: usize,
    search_ready: bool,
    review_closed: bool,
    review_results_ready: bool,
    observed_path_present: Option<bool>,
    review_state: Option<(bool, CleanupMode, bool, bool, bool)>,
    review_error: Option<String>,
    review_phase: Option<&'static str>,
    message: Option<String>,
    interest: Option<super::paged_interest::InterestToken>,
}

#[cfg(test)]
struct TestSelectionJob(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl Drop for TestSelectionJob {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct IndexedCapture {
    generation: u64,
    scope: crate::file_type::IndexedCaptureScope,
    docker: Vec<crate::docker::DockerObject>,
    mode: Option<CleanupMode>,
    input: Input,
    help: ShortcutHelp,
}

struct MultiCapture {
    worker: Option<source_proofs::ProofWorker>,
    type_proof: Option<type_replay::TypeProofWorker>,
    retained_type_scopes: Option<Vec<crate::cleanup::IndexedScopeMarks>>,
    fence: source_proofs::ProofFence,
    scope: crate::file_type::IndexedCaptureScope,
    docker: Vec<crate::docker::DockerObject>,
    types_generation: Option<u64>,
    types_scope: Option<crate::cleanup::IndexedScopeMarks>,
    proven_scopes: Option<Vec<crate::cleanup::IndexedScopeMarks>>,
    input: Input,
    help: ShortcutHelp,
}

impl MultiCapture {
    fn event(&mut self, event: &Event) -> CaptureEvent {
        if self
            .help
            .event(&mut self.input, event, Context::CleanupProgress)
            .is_some()
            || matches!(event, Event::Resize(..))
        {
            CaptureEvent::Redraw
        } else if let Event::Key(key) = event
            && self.input.resolve(*key, Context::CleanupProgress) == Some(Action::Escape)
        {
            CaptureEvent::Cancel
        } else {
            CaptureEvent::Wait
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CaptureEvent {
    Wait,
    Redraw,
    Cancel,
}

impl IndexedCapture {
    fn accepts(
        &self,
        generation: u64,
        captured: &crate::file_type::IndexedCaptureScope,
        source: &crate::snapshot::Entry,
        browse: &crate::snapshot::Entry,
        revision: Revision,
    ) -> bool {
        generation == self.generation
            && captured.matches(source, browse, revision)
            && self.scope.matches(source, browse, revision)
    }

    fn event(&mut self, event: &Event) -> CaptureEvent {
        if self
            .help
            .event(&mut self.input, event, Context::CleanupProgress)
            .is_some()
            || matches!(event, Event::Resize(..))
        {
            CaptureEvent::Redraw
        } else if let Event::Key(key) = event
            && self.input.resolve(*key, Context::CleanupProgress) == Some(Action::Escape)
        {
            CaptureEvent::Cancel
        } else {
            CaptureEvent::Wait
        }
    }
}

struct IndexedModal {
    host: super::cleanup_review::IndexedReviewHost,
    scope: crate::file_type::IndexedCaptureScope,
    multi_fence: Option<source_proofs::ProofFence>,
    type_proof: Option<type_replay::TypeProofWorker>,
    input: Input,
    help: ShortcutHelp,
}

fn poll_indexed_modal<R: FrameSource>(
    modal: &mut IndexedModal,
    map: Option<&MapApp<'_, R>>,
) -> (bool, bool) {
    let matches = map.is_some_and(|map| {
        map.revision.is_some_and(|revision| {
            map.snapshot
                .entry(map.state.browse_root())
                .is_some_and(|browse| modal.scope.matches(map.snapshot.root(), browse, revision))
        })
    });
    let invalidated = !matches && modal.host.invalidate_scope(&mut modal.input);
    match modal.host.poll() {
        super::cleanup_review::IndexedReviewHostEvent::Closed => (true, true),
        super::cleanup_review::IndexedReviewHostEvent::Redraw => (true, false),
        _ => (invalidated, false),
    }
}

/// Keep a multi-source review non-confirmable if the stream or frozen
/// selection changed after proof completion, even at the same watermark.
fn invalidate_unready_multi_modal<R: FrameSource>(
    workspace: &mut Workspace,
    map: Option<&MapApp<'_, R>>,
) -> bool {
    let Some(fence) = workspace
        .indexed_review
        .as_ref()
        .and_then(|modal| modal.multi_fence.as_ref())
    else {
        return false;
    };
    let valid = !workspace.flags_changed
        && workspace.gap_barrier.is_none()
        && !workspace.page_loading
        && workspace.source_jump.is_none()
        && workspace.selection_generation == fence.generation
        && map.is_some_and(|map| {
            map.types
                .as_ref()
                .map(super::types::TypePanel::mark_generation)
                == fence.types_generation
                && if let Some(proof) = workspace
                    .indexed_review
                    .as_ref()
                    .and_then(|modal| modal.type_proof.as_ref())
                {
                    proof.valid() && type_ledger_matches(workspace, map)
                } else {
                    !has_prior_type_marks(map)
                }
        })
        && map.is_some_and(|map| {
            map.revision == Some(fence.revision)
                && map.snapshot.root().path == fence.source
                && map.snapshot.root().object == fence.source_object
                && map
                    .snapshot
                    .entry(map.state.browse_root())
                    .is_some_and(|browse| {
                        browse.id == fence.browse && browse.object == fence.browse_object
                    })
        })
        && workspace
            .paged
            .as_ref()
            .zip(workspace.displayed_page.as_ref())
            .is_some_and(|(feed, displayed)| {
                let latest = feed.view.borrow();
                multi_feed_ready(feed, &latest, fence.revision, displayed)
            });
    if valid {
        return false;
    }
    let modal = workspace.indexed_review.as_mut().expect("multi modal");
    modal.host.invalidate_scope(&mut modal.input)
}

/// Compare the entire current and suspended selection with the mark-time
/// ledger. Duplicates and unknown evidence remain non-actionable.
fn type_ledger_matches<R: FrameSource>(workspace: &Workspace, map: &MapApp<'_, R>) -> bool {
    !workspace.type_marks.has_unresolved()
        && workspace.type_marks.matches_live(
            map.type_recovery.marked_scopes().chain(
                map.types
                    .iter()
                    .flat_map(super::types::TypePanel::marked_scopes),
            ),
        )
}

fn has_prior_type_marks<R: FrameSource>(map: &MapApp<'_, R>) -> bool {
    map.type_recovery.unresolved_count() > 0
        || map
            .types
            .as_ref()
            .is_some_and(super::types::TypePanel::has_noncurrent_mark)
}

fn start_ranked_worker(
    client: Client,
    #[cfg(test)] running: Arc<std::sync::atomic::AtomicUsize>,
) -> io::Result<crate::file_type::RankedTypeWorker> {
    #[cfg(test)]
    {
        crate::file_type::RankedTypeWorker::start_tracked(client, running)
    }
    #[cfg(not(test))]
    {
        crate::file_type::RankedTypeWorker::start(client)
    }
}

fn start_selection_proof<R: FrameSource>(
    workspace: &mut Workspace,
    map: &MapApp<'_, R>,
    fence: source_proofs::ProofFence,
) -> io::Result<selection_proof::SummaryProof> {
    let client = workspace
        .client
        .clone()
        .ok_or_else(|| io::Error::other("index client unavailable"))?;
    let frame = workspace
        .displayed_page
        .clone()
        .ok_or_else(|| io::Error::other("index page unavailable"))?;
    let marks = workspace.selection.filesystem();
    if marks.len() > super::paged_projection::MAX_TRACKED {
        return Err(io::Error::other("too many marked paths"));
    }
    let mut grouped: std::collections::BTreeMap<PathBuf, Vec<FilesystemMark>> =
        std::collections::BTreeMap::new();
    for mark in marks {
        grouped
            .entry(mark.source_root().to_path_buf())
            .or_default()
            .push(mark.clone());
    }
    if grouped.len() > 16 {
        return Err(io::Error::other("too many marked roots"));
    }
    let mut inputs = source_proofs::ProofInputs::default();
    for (root, marks) in grouped {
        let active_saved = if root == map.snapshot.root().path {
            let extras: Vec<_> = marks
                .iter()
                .filter_map(|mark| {
                    workspace
                        .mark_evidence
                        .get(mark.path())
                        .filter(|(at, _)| *at == fence.revision)
                        .map(|(_, entry)| entry.clone())
                })
                .collect();
            Some(saved_sources::SavedSource::capture(
                frame.clone(),
                map.state.clone(),
                super::PagedHistory::default(),
                fence.revision,
                extras.clone(),
                marks.len().saturating_sub(extras.len()),
                true,
            ))
        } else {
            None
        };
        let saved = match active_saved.as_ref() {
            Some(saved) => Some(saved),
            None => workspace
                .saved_sources
                .get_mut(&root)
                .ok()
                .map(|saved| &*saved),
        }
        .ok_or_else(|| io::Error::other("saved source evidence is unavailable"))?;
        inputs.add(
            saved,
            &marks,
            &workspace.mark_evidence,
            &workspace.quarantined_marks,
        )?;
    }
    let source_inputs = (!marks.is_empty()).then_some(inputs);
    let types = (!workspace.type_marks.is_empty()).then(|| workspace.type_marks.clone());
    selection_proof::SummaryProof::start(
        client,
        source_inputs,
        types,
        fence,
        &workspace.summary_source_admission,
        &workspace.summary_type_admission,
        std::env::temp_dir(),
        BACKGROUND_POLL,
        Duration::from_secs(30),
        #[cfg(test)]
        workspace.selection_jobs_running.clone(),
        #[cfg(test)]
        if workspace.type_marks.len() == 3 {
            workspace.summary_result_probe.clone()
        } else {
            None
        },
        #[cfg(test)]
        if workspace.type_marks.len() == 3 {
            workspace.summary_stage_probe.clone()
        } else {
            None
        },
    )
}

fn indexed_capture_targets(
    selection: &CleanupSelection,
    mode: Option<CleanupMode>,
    has_types: bool,
    source: &crate::snapshot::Entry,
    focused: Option<&crate::snapshot::Entry>,
) -> (Vec<FilesystemMark>, Vec<crate::docker::DockerObject>) {
    let mut filesystem: Vec<_> = selection
        .filesystem()
        .iter()
        .filter(|mark| mark.source_root() == source.path)
        .cloned()
        .collect();
    if mode.is_some()
        && filesystem.is_empty()
        && !has_types
        && let Some(entry) = focused
        && let Some(mark) = FilesystemMark::from_indexed(source, entry, vec!["Focused path".into()])
    {
        filesystem.push(mark);
    }
    let docker = if mode.is_some() {
        Vec::new()
    } else {
        selection.docker().to_vec()
    };
    (filesystem, docker)
}

fn multi_feed_ready(
    feed: &PagedFeed,
    view: &PagedView,
    revision: Revision,
    displayed: &paged_live::PagedSnapshot,
) -> bool {
    view.connected
        && !view.refreshing
        && view.problem.is_none()
        && view.observed == Some(revision)
        && view.frame.as_ref().is_some_and(|frame| {
            frame.page.watermark == revision
                && frame.request == displayed.request
                && frame.snapshot.root().path == displayed.snapshot.root().path
                && frame.snapshot.root().object == displayed.snapshot.root().object
        })
        && view.transition_revision.is_none()
        && view.identity_changes.is_empty()
        && feed.interest_ready(view)
}

fn multi_handoff_ready<R: FrameSource>(workspace: &Workspace, map: &MapApp<'_, R>) -> bool {
    let Some(capture) = &workspace.multi_capture else {
        return false;
    };
    let Some(browse) = map.snapshot.entry(map.state.browse_root()) else {
        return false;
    };
    let fence = &capture.fence;
    !workspace.flags_changed
        && workspace.gap_barrier.is_none()
        && !workspace.page_loading
        && workspace.source_jump.is_none()
        && !workspace.interest_blocked
        && workspace.selection_generation == fence.generation
        && map
            .types
            .as_ref()
            .map(super::types::TypePanel::mark_generation)
            == fence.types_generation
        && (if let Some(proof) = capture.type_proof.as_ref() {
            proof.valid() && type_ledger_matches(workspace, map)
        } else {
            !has_prior_type_marks(map)
        })
        && map.revision == Some(fence.revision)
        && map.snapshot.root().path == fence.source
        && map.snapshot.root().object == fence.source_object
        && browse.id == fence.browse
        && browse.object == fence.browse_object
        && capture
            .scope
            .matches(map.snapshot.root(), browse, fence.revision)
        && workspace
            .paged
            .as_ref()
            .zip(workspace.displayed_page.as_ref())
            .is_some_and(|(feed, displayed)| {
                let latest = feed.view.borrow();
                multi_feed_ready(feed, &latest, fence.revision, displayed)
            })
}

#[derive(Clone, PartialEq, Eq)]
struct TypeLoadKey {
    source: PathBuf,
    source_object: Option<crate::snapshot::ObjectId>,
    browse: crate::snapshot::EntryId,
    browse_object: Option<crate::snapshot::ObjectId>,
    revision: Revision,
}

struct TypePending {
    generation: u64,
    key: TypeLoadKey,
    navigation: super::types::RankedTypeNavigation,
}

#[derive(Clone)]
enum PageTransition {
    Install {
        directory: crate::snapshot::EntryId,
        revision: Revision,
        promote: bool,
    },
    ReadOnlyBrowse {
        directory: crate::snapshot::EntryId,
        source: PathBuf,
        from: crate::snapshot::EntryId,
        revision: Revision,
    },
    Recover {
        target: crate::snapshot::Entry,
        chain: Vec<crate::snapshot::Entry>,
        revision: Revision,
        from_root: crate::snapshot::EntryId,
        from_browse: crate::snapshot::EntryId,
    },
    Restore {
        direction: super::HistoryDirection,
        target: super::HistoryTarget,
    },
    Search {
        revision: Revision,
        entry: crate::snapshot::Entry,
    },
}

impl TypeLoadKey {
    fn matches<R: FrameSource>(&self, map: &MapApp<'_, R>) -> bool {
        map.revision == Some(self.revision)
            && map.snapshot.root().path == self.source
            && map.snapshot.root().object == self.source_object
            && map.state.browse_root() == self.browse
            && map
                .snapshot
                .entry(self.browse)
                .is_some_and(|entry| entry.object == self.browse_object)
    }
}

struct EditRefresh {
    snapshot: Option<(Arc<Snapshot>, Arc<Snapshot>)>,
    message: String,
}

struct TreeSearchJob {
    request: SearchFetch,
    cancel: Arc<AtomicBool>,
    job: Job<Result<SearchResult, TreeWorkError>>,
}

struct PageSeek {
    candidate: Arc<paged_live::PagedSnapshot>,
    job: Job<Result<paged_live::SeekResult, String>>,
}

struct RefreshProbeJob {
    plan: super::paged_refresh::PagedRefresh,
    candidate: Arc<paged_live::PagedSnapshot>,
    job: Job<Result<paged_live::RefreshProbe, String>>,
}

struct RefreshPage {
    plan: super::paged_refresh::PagedRefresh,
    entry: crate::snapshot::Entry,
}

struct SearchSeek {
    entry: crate::snapshot::Entry,
    revision: Revision,
    job: Job<Result<paged_live::SeekResult, String>>,
}

enum SourceJump {
    Preparing {
        entry: Option<crate::snapshot::Entry>,
        warning: Option<String>,
        job: Job<Result<paged_live::PagedSnapshot, String>>,
    },
    Replaying {
        feed: PagedFeed,
        saved: Box<saved_sources::SavedSource>,
        fallback: Option<PathBuf>,
        warning: Option<String>,
    },
}

struct SummaryJob {
    key: SelectionKey,
    fence: source_proofs::ProofFence,
    type_generation: u64,
    proof: selection_proof::SummaryProof,
}

#[derive(Clone, PartialEq, Eq)]
struct SelectionKey {
    generation: u64,
    revision: Revision,
    root: PathBuf,
    root_object: Option<crate::snapshot::ObjectId>,
}

#[cfg(test)]
impl SelectionKey {
    fn matches(
        &self,
        generation: u64,
        revision: Option<Revision>,
        root: &crate::snapshot::Entry,
    ) -> bool {
        self.generation == generation
            && Some(self.revision) == revision
            && self.root == root.path
            && self.root_object == root.object
    }
}

enum TreeWorkError {
    Changed,
    Other(String),
}

fn tree_work_error(error: FrameError) -> TreeWorkError {
    if error
        .downcast_ref::<crate::api::Error>()
        .is_some_and(crate::api::Error::watermark_changed)
    {
        TreeWorkError::Changed
    } else {
        TreeWorkError::Other(error.to_string())
    }
}

impl Drop for TreeSearchJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Workspace {
    fn retry_rank_failure(
        &mut self,
        key: &TypeLoadKey,
        error: &crate::file_type::RemoteTypeError,
    ) -> bool {
        if matches!(
            error,
            crate::file_type::RemoteTypeError::SessionUnavailable
                | crate::file_type::RemoteTypeError::RankUnavailable
        ) && self.type_retry.as_ref() != Some(key)
        {
            self.type_retry = Some(key.clone());
            true
        } else {
            false
        }
    }
    fn file_target<R: FrameSource>(&self, map: &MapApp<'_, R>) -> Option<FileTarget> {
        let entry = map.active_entry()?;
        if map.panels.focus() == super::panels::Pane::Tree
            && let Some(tree) = &map.remote_tree
        {
            if Some(tree.revision()) != map.revision {
                return None;
            }
            FileTarget::from_indexed(map.snapshot.root(), entry, |id| {
                tree.entry(id).or_else(|| map.snapshot.entry(id))
            })
        } else {
            FileTarget::from_snapshot(&map.snapshot, entry.id)
        }
    }

    fn verified_native_root(&self, snapshot: &Snapshot) -> bool {
        self.local_preview.is_none()
            && (self.local
                || self.local_file_root.as_deref().is_some_and(|root| {
                    dunce::simplified(root) == dunce::simplified(&snapshot.root().path)
                }))
    }

    fn edit<R: FrameSource>(
        &mut self,
        map: &MapApp<'_, R>,
        session: &mut Session,
        mouse: bool,
    ) -> io::Result<()> {
        if self.edit_refresh.is_some() {
            return Ok(());
        }
        if !self.verified_native_root(&map.snapshot) {
            self.file_message = Some(
                "Editing requires a local scan or a verified --local-file-actions root".into(),
            );
            return Ok(());
        }
        let Some(target) = self.file_target(map) else {
            self.file_message = Some("Choose a local regular file to edit".into());
            return Ok(());
        };
        if let Err(error) = target.check_for_edit() {
            self.file_message = Some(format!("Cannot edit selected file: {error}"));
            return Ok(());
        }

        session.restore()?;
        let edited = file_editor::launch(target.path(), file_editor::configured_editor());
        session.enter(mouse)?;

        let original = map.shared_snapshot();
        let local = self.local;
        let client = if local { &self.reconcile } else { &self.client }.clone();
        self.file_message = Some("Refreshing edited file".into());
        self.edit_refresh = Some(Job::start(move || {
            let mut message = match edited {
                Ok(status) if status.success() => "Editor closed".to_owned(),
                Ok(status) => format!("Editor exited with {status}"),
                Err(error) => format!("Editor launch failed: {error}"),
            };
            let snapshot = if local {
                match target.rescan(&original) {
                    Ok(snapshot) => Some((original, Arc::new(snapshot))),
                    Err(error) => {
                        message.push_str(&format!(" | local refresh failed: {error}"));
                        None
                    }
                }
            } else {
                None
            };
            if let Some(client) = client {
                match reconcile_edited_path(&client, target.root(), target.path()) {
                    Ok(()) => message.push_str(" | index reconciled"),
                    Err(crate::api::Error::ReconcileStillRunning) => {
                        message.push_str(" | index reconciliation still running");
                    }
                    Err(error) => message.push_str(&format!(" | index refresh failed: {error}")),
                }
            }
            EditRefresh { snapshot, message }
        })?);
        Ok(())
    }

    fn open_native<R: FrameSource>(&mut self, map: &MapApp<'_, R>) -> io::Result<()> {
        if self.desktop_open.is_some() {
            return Ok(());
        }
        if !self.verified_native_root(&map.snapshot) {
            self.file_message = Some(
                "Desktop opening requires a local scan or a verified --local-file-actions root"
                    .into(),
            );
            return Ok(());
        }
        let Some(target) = self.file_target(map) else {
            self.file_message = Some("Select a verified local file or directory to open".into());
            return Ok(());
        };
        self.desktop_open = Some(Job::start(move || native_open::open(&target))?);
        Ok(())
    }

    fn open_volumes(&mut self, glyphs: super::Glyphs) -> io::Result<()> {
        if self.volume.is_none() && self.volume_job.is_none() {
            self.volume_job = Some(Job::start(move || {
                crate::volumes::inspect(&[]).lines(glyphs)
            })?);
        }
        self.volume_open = true;
        Ok(())
    }
    fn open_review<R: FrameSource>(
        &mut self,
        app: Option<&mut MapApp<'_, R>>,
        vim: bool,
        mode: Option<CleanupMode>,
        read_only: bool,
    ) -> Result<(), FrameError> {
        if self.local_preview.is_some() {
            self.file_message = Some("Cleanup is unavailable for an unfinished scan".into());
            return Ok(());
        }
        if read_only {
            self.popup = Some(super::popup_box::PopupBox {
                title: "Deletion disabled",
                message: "Cannot delete files or directories while --read-only is enabled.\n\nPress Esc or Enter to close.",
                warning: false,
            });
            return Ok(());
        }
        let protected_mark = self
            .selection
            .filesystem()
            .iter()
            .any(|mark| super::protected_paths::protected(mark.path()));
        let protected_focus = app
            .as_ref()
            .and_then(|map| map.active_entry())
            .is_some_and(|entry| super::protected_paths::protected(&entry.path));
        // A type selection can span the entire source, including entries not loaded in a page.
        let protected_type_scope = self.type_marks.has_protected_scope()
            || app.as_ref().is_some_and(|map| {
                map.types
                    .as_ref()
                    .is_some_and(|types| types.marked_keys().next().is_some())
                    && super::protected_paths::protected(&map.snapshot.root().path)
            });
        if protected_mark || (mode.is_some() && protected_focus) || protected_type_scope {
            self.popup = Some(super::popup_box::PopupBox {
                title: "System or package files",
                message: "This selection may contain operating system or package-managed files. Deleting them can damage your system.\n\nEnter: open confirmation (no deletion yet)    Esc: cancel",
                warning: true,
            });
            self.pending_review = Some(mode);
            return Ok(());
        }
        self.open_review_inner(app, vim, mode)
    }

    fn open_review_inner<R: FrameSource>(
        &mut self,
        app: Option<&mut MapApp<'_, R>>,
        vim: bool,
        mode: Option<CleanupMode>,
    ) -> Result<(), FrameError> {
        if self.local_preview.is_some() {
            self.file_message = Some("Cleanup is unavailable for an unfinished scan".into());
            return Ok(());
        }
        if self.paged.is_some() {
            if let Some(map) = app {
                self.start_indexed_capture(map, vim, mode)?;
            } else {
                self.file_message = Some("Indexed review requires an active map".into());
            }
            return Ok(());
        }
        let mut selection = if mode.is_some() {
            self.selection.filesystem_only()
        } else {
            self.selection.clone()
        };
        let (revision, snapshot) = match app {
            Some(map) => {
                if map.types.is_some() {
                    map.prepare_types();
                }
                let marked_cohort = map
                    .types
                    .as_ref()
                    .is_some_and(|types| types.marked_keys().next().is_some());
                if let Some(types) = &map.types
                    && let Some(selected) = types.review_selection([])
                {
                    for id in selected.entries {
                        if let Some(mark) = crate::cleanup::FilesystemMark::from_snapshot(
                            &map.snapshot,
                            id,
                            vec!["Marked file type".into()],
                        ) {
                            selection.flag_filesystem(mark);
                        }
                    }
                }
                if mode.is_some()
                    && !marked_cohort
                    && selection.filesystem().is_empty()
                    && let Some(entry) = map.active_entry()
                    && entry.id != map.state.browse_root()
                    && let Some(mark) = FilesystemMark::from_snapshot(
                        &map.snapshot,
                        entry.id,
                        vec!["Focused path".into()],
                    )
                {
                    selection.flag_filesystem(mark);
                }
                map.reset_input();
                (map.revision, Some(map.shared_snapshot()))
            }
            None => self
                .search_source
                .as_ref()
                .map_or((None, None), |(revision, snapshot)| {
                    (Some(*revision), Some(snapshot.clone()))
                }),
        };
        self.review = Some(Review::open(
            selection,
            snapshot,
            revision,
            self.local,
            self.reconcile.clone(),
            vim,
            mode,
        )?);
        Ok(())
    }

    fn start_indexed_capture<R: FrameSource>(
        &mut self,
        map: &mut MapApp<'_, R>,
        vim: bool,
        mode: Option<CleanupMode>,
    ) -> Result<(), FrameError> {
        #[cfg(test)]
        {
            self.review_attempts += 1;
        }
        // Summary proofs are read-only and can restart after the modal.
        // Cancel them before cleanup proof feeds start; teardown is asynchronous.
        self.summary_job = None;
        map.pending_remote_selection(&self.selection, self.type_marks.len());
        if self.interest_blocked {
            self.file_message =
                Some("Displayed identity evidence is unavailable; wait for refresh".into());
            return Ok(());
        }
        let source_path = &map.snapshot.root().path;
        if mode.is_none()
            && (has_prior_type_marks(map)
                || self
                    .selection
                    .filesystem()
                    .iter()
                    .any(|mark| mark.source_root() != source_path))
        {
            self.start_multi_capture(map, vim)?;
            return Ok(());
        }
        if self.quarantine_all_marks
            || self.selection.filesystem().iter().any(|mark| {
                mark.source_root() == source_path && self.quarantined_marks.contains(mark.path())
            })
        {
            self.file_message =
                Some("Marked paths have unresolved history; unmark them before review".into());
            return Ok(());
        }
        if self.type_pending.is_some() {
            self.file_message = Some("Wait for file types to refresh before review".into());
            return Ok(());
        }
        let Some((client, revision, browse)) =
            self.client
                .clone()
                .zip(map.revision)
                .and_then(|(client, revision)| {
                    map.snapshot
                        .entry(map.state.browse_root())
                        .cloned()
                        .map(|browse| (client, revision, browse))
                })
        else {
            self.file_message = Some("Indexed review is unavailable while loading".into());
            return Ok(());
        };
        let source = map.snapshot.root().clone();
        let scope = match crate::file_type::IndexedCaptureScope::new(&source, &browse, revision) {
            Ok(scope) => scope,
            Err(error) => {
                self.file_message = Some(format!("Indexed review unavailable: {error}"));
                return Ok(());
            }
        };
        let has_types = map
            .types
            .as_ref()
            .is_some_and(|panel| panel.marked_keys().next().is_some());
        let types = if has_types {
            if !map.remote_types_ready {
                self.file_message = Some("Wait for file types to refresh before review".into());
                return Ok(());
            }
            match map
                .types
                .as_ref()
                .expect("marked panel")
                .freeze_ranked_marks()
            {
                Ok(marks) => marks,
                Err(error) => {
                    self.file_message = Some(format!("Indexed review unavailable: {error}"));
                    return Ok(());
                }
            }
        } else {
            None
        };
        let (filesystem, docker) = indexed_capture_targets(
            &self.selection,
            mode,
            types.is_some(),
            &source,
            map.active_entry(),
        );
        if filesystem.is_empty() && types.is_none() && !docker.is_empty() {
            self.review = Some(Review::open_provider_preview(self.selection.clone(), vim)?);
            self.file_message = None;
            map.reset_input();
            return Ok(());
        }
        if filesystem.is_empty() && types.is_none() && docker.is_empty() {
            self.file_message = Some("No eligible selection to review".into());
            return Ok(());
        }
        let worker = match &mut self.type_worker {
            Some(worker) => worker,
            slot @ None => slot.insert(start_ranked_worker(
                client,
                #[cfg(test)]
                self.ranked_jobs_running.clone(),
            )?),
        };
        let generation = worker.request_indexed_capture(crate::file_type::IndexedCaptureRequest {
            directory: std::env::temp_dir(),
            scope: scope.clone(),
            filesystem,
            types,
        });
        self.type_pending = None;
        self.indexed_capture = Some(IndexedCapture {
            generation,
            scope,
            docker,
            mode,
            input: Input::new(vim),
            help: ShortcutHelp::default(),
        });
        self.file_message = None;
        map.reset_input();
        Ok(())
    }

    fn start_multi_capture<R: FrameSource>(
        &mut self,
        map: &mut MapApp<'_, R>,
        vim: bool,
    ) -> Result<(), FrameError> {
        if self.multi_capture.is_some() || self.indexed_capture.is_some() {
            self.file_message = Some("A cleanup review is already being prepared".into());
            return Ok(());
        }
        if self.quarantine_all_marks
            || !self.quarantined_marks.is_empty()
            || self.flags_changed
            || self.interest_blocked
            || self.gap_barrier.is_some()
            || self.page_loading
            || self.source_jump.is_some()
        {
            self.file_message =
                Some("Marked paths have unresolved history; wait or unmark before review".into());
            return Ok(());
        }
        let prior_types = has_prior_type_marks(map);
        if prior_types && !type_ledger_matches(self, map) {
            self.file_message =
                Some("File-type marks have unresolved history; unmark them before review".into());
            return Ok(());
        }
        let Some((client, frame, revision, browse)) = self
            .client
            .clone()
            .zip(self.displayed_page.clone())
            .zip(map.revision)
            .and_then(|((client, frame), revision)| {
                map.snapshot
                    .entry(map.state.browse_root())
                    .cloned()
                    .map(|browse| (client, frame, revision, browse))
            })
        else {
            self.file_message = Some("Indexed review is unavailable while loading".into());
            return Ok(());
        };
        let Some(feed) = &self.paged else {
            return Ok(());
        };
        let latest = feed.view.borrow().clone();
        if frame.page.watermark != revision || !multi_feed_ready(feed, &latest, revision, &frame) {
            self.file_message = Some("Wait for the index to catch up before review".into());
            return Ok(());
        }
        let Some(scope) =
            crate::file_type::IndexedCaptureScope::new(map.snapshot.root(), &browse, revision).ok()
        else {
            self.file_message = Some("Indexed review scope is unavailable".into());
            return Ok(());
        };
        let has_types = map
            .types
            .as_ref()
            .is_some_and(|panel| panel.marked_keys().next().is_some());
        if self.type_pending.is_some() || (has_types && !map.remote_types_ready) {
            self.file_message = Some("Wait for file types to refresh before review".into());
            return Ok(());
        }
        let types = if has_types && !prior_types {
            match map
                .types
                .as_ref()
                .expect("marked panel")
                .freeze_ranked_marks()
            {
                Ok(Some(types)) => Some(types),
                Ok(None) => {
                    self.file_message =
                        Some("File-type marks are not ready for indexed review".into());
                    return Ok(());
                }
                Err(error) => {
                    self.file_message = Some(format!("Cannot freeze file-type marks: {error}"));
                    return Ok(());
                }
            }
        } else {
            None
        };
        let marks = self.selection.filesystem();
        if marks.len() > super::paged_projection::MAX_TRACKED {
            self.file_message = Some("Too many marked paths to prove safely".into());
            return Ok(());
        }
        let mut grouped: std::collections::BTreeMap<PathBuf, Vec<FilesystemMark>> =
            std::collections::BTreeMap::new();
        for mark in marks {
            grouped
                .entry(mark.source_root().to_path_buf())
                .or_default()
                .push(mark.clone());
        }
        if grouped.len() > 16 {
            self.file_message = Some("Too many marked source roots".into());
            return Ok(());
        }
        let mut inputs = source_proofs::ProofInputs::default();
        for (root, marks) in grouped {
            let active = root == map.snapshot.root().path;
            let active_saved = if active {
                let extras: Vec<_> = marks
                    .iter()
                    .filter_map(|mark| {
                        self.mark_evidence
                            .get(mark.path())
                            .filter(|(at, _)| *at == revision)
                            .map(|(_, entry)| entry.clone())
                    })
                    .collect();
                Some(saved_sources::SavedSource::capture(
                    frame.clone(),
                    map.state.clone(),
                    super::PagedHistory::default(),
                    revision,
                    extras.clone(),
                    marks.len().saturating_sub(extras.len()),
                    true,
                ))
            } else {
                None
            };
            let saved = match active_saved.as_ref() {
                Some(saved) => Some(saved),
                None => self.saved_sources.get_mut(&root).ok().map(|saved| &*saved),
            };
            let Some(saved) = saved else {
                self.file_message =
                    Some("Saved source evidence is unavailable; visit the source and retry".into());
                return Ok(());
            };
            if inputs
                .add(saved, &marks, &self.mark_evidence, &self.quarantined_marks)
                .is_err()
            {
                self.file_message = Some("Marked source evidence exceeds the safe limit".into());
                return Ok(());
            }
        }
        let fence = source_proofs::ProofFence {
            generation: self.selection_generation,
            types_generation: map
                .types
                .as_ref()
                .map(super::types::TypePanel::mark_generation),
            revision,
            source: map.snapshot.root().path.clone(),
            source_object: map.snapshot.root().object,
            browse: browse.id,
            browse_object: browse.object,
        };
        let worker = if marks.is_empty() {
            None
        } else {
            match source_proofs::ProofWorker::start(
                client.clone(),
                inputs,
                fence.clone(),
                &self.proof_admission,
                std::env::temp_dir(),
                BACKGROUND_POLL,
                Duration::from_secs(30),
            ) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    self.file_message =
                        Some(format!("Cannot prepare multi-source review: {error}"));
                    return Ok(());
                }
            }
        };
        let type_proof = if prior_types {
            match type_replay::TypeProofWorker::start(
                client.clone(),
                self.type_marks.clone(),
                revision,
                &self.type_proof_admission,
                std::env::temp_dir(),
                BACKGROUND_POLL,
                Duration::from_secs(30),
            ) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    self.file_message = Some(format!("Cannot prepare file-type proof: {error}"));
                    return Ok(());
                }
            }
        } else {
            None
        };
        let no_filesystem = worker.is_none();
        let types_generation = if let Some(types) = types {
            let type_worker = match &mut self.type_worker {
                Some(worker) => worker,
                slot @ None => slot.insert(start_ranked_worker(
                    client,
                    #[cfg(test)]
                    self.ranked_jobs_running.clone(),
                )?),
            };
            Some(
                type_worker.request_indexed_capture(crate::file_type::IndexedCaptureRequest {
                    directory: std::env::temp_dir(),
                    scope: scope.clone(),
                    filesystem: Vec::new(),
                    types: Some(types),
                }),
            )
        } else {
            None
        };
        self.multi_capture = Some(MultiCapture {
            worker,
            type_proof,
            retained_type_scopes: None,
            fence,
            scope,
            docker: self.selection.docker().to_vec(),
            types_generation,
            types_scope: None,
            proven_scopes: no_filesystem.then(Vec::new),
            input: Input::new(vim),
            help: ShortcutHelp::default(),
        });
        self.file_message = None;
        map.reset_input();
        Ok(())
    }
}

fn reconcile_edited_path(
    client: &Client,
    root: &Path,
    path: &Path,
) -> Result<(), crate::api::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(client.reconcile_path_after_mutation(root, path))
}

pub(super) fn run_volume(
    volume: VolumeView,
    glyphs: super::Glyphs,
    palette: TerminalPalette,
    vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    with_terminal(
        "the volume inspector",
        "volumes",
        false,
        |terminal, session| {
            let workspace = Workspace {
                volume: Some(volume),
                volume_open: true,
                ..Workspace::default()
            };
            let options = Options {
                glyphs,
                mouse: false,
                ..Options::default()
            };
            event_loop::<TerminalMapSource>(
                terminal,
                session,
                None,
                options,
                None,
                Some((workspace, None, palette)),
                vim,
                fps,
            )
        },
    )
}

pub(super) fn run_query(
    search: SearchPane,
    client: Option<Client>,
    mut options: Options,
    palette: TerminalPalette,
    vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    options.resolve_for_terminal();
    sync_options_theme(&mut options, palette);
    with_terminal(
        "indexed search",
        "search",
        options.mouse,
        |terminal, session| {
            let workspace = Workspace {
                client,
                search: Some(search),
                search_open: true,
                starts_in_search: true,
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                None,
                options,
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                vim,
                fps,
            )
        },
    )
}

/// Open an interactive terminal over an existing immutable snapshot.
pub fn run(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
) -> Result<(), FrameError> {
    run_with_vim(snapshot, options, renderer, false)
}

/// Open an interactive terminal with the effective Vim preference.
pub fn run_with_vim(
    snapshot: &Snapshot,
    mut options: Options,
    renderer: impl FrameSource,
    vim: bool,
) -> Result<(), FrameError> {
    options.resolve_for_terminal();
    with_terminal("the disk map", "map", options.mouse, |terminal, session| {
        let mut app = MapApp::new(snapshot, options, renderer);
        app.set_vim(vim);
        event_loop(
            terminal,
            session,
            Some(app),
            options,
            None,
            None,
            vim,
            DEFAULT_FPS,
        )
    })
}

/// Open the local map and enable the Config route with the launch settings.
pub fn run_configured(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    run_configured_at(
        snapshot,
        options,
        renderer,
        config,
        scope,
        palette,
        DEFAULT_FPS,
    )
}

pub fn run_configured_at(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    configured_map(
        std::slice::from_ref(snapshot),
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        false,
        None,
    )
}

/// Open several local scans with independent map, tree, and browse history.
pub fn run_roots_configured(
    snapshots: &[Snapshot],
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    run_roots_configured_at(
        snapshots,
        options,
        renderer,
        config,
        scope,
        palette,
        DEFAULT_FPS,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Native root launch options and optional indexed refresh"
)]
pub fn run_roots_configured_at(
    snapshots: &[Snapshot],
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    index: Option<Client>,
) -> Result<(), FrameError> {
    configured_map(
        snapshots,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        false,
        Some(LocalCleanup { index }),
    )
}

struct LocalCleanup {
    index: Option<Client>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Native scan uses the same launch options plus an optional index"
)]
pub fn run_local_configured(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    index: Option<Client>,
) -> Result<(), FrameError> {
    configured_map(
        std::slice::from_ref(snapshot),
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        false,
        Some(LocalCleanup { index }),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Local launch settings include appearance and reconciliation"
)]
pub fn run_local_appearance(
    snapshots: &[Snapshot],
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    index: Option<Client>,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    configured_map(
        snapshots,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance.eligible(),
        Some(LocalCleanup { index }),
    )
}

/// Show a committed snapshot without starting a scan or granting local cleanup authority.
#[expect(clippy::too_many_arguments, reason = "Snapshot-only launch settings")]
pub fn run_existing_appearance(
    snapshots: &[Snapshot],
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    configured_map(
        snapshots,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance.eligible(),
        None,
    )
}

/// Show an empty local map immediately, then publish bounded provisional scans.
#[expect(clippy::too_many_arguments, reason = "Local map launch options")]
pub fn run_local_scanning(
    root: PathBuf,
    database: Option<PathBuf>,
    refresh: bool,
    ntfs_mft: bool,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    index: Option<Client>,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    let vim = config.open(scope.clone())?.vim_bindings()?;
    let placeholder = LocalScanFeed::placeholder(&root)?;
    with_terminal_appearance(
        "the disk map",
        "map",
        options.mouse,
        appearance.eligible(),
        |terminal, session| {
            let mut app = MapApp::shared(placeholder, options, renderer);
            app.set_vim(vim);
            app.set_config_available(true);
            app.input.set_types_available(true);
            app.input.set_workspace_available(false, false);
            // Draw before starting traversal, so the first visible frame never waits on a scan.
            terminal.try_draw(|frame| -> io::Result<()> {
                let area = frame.area();
                app.draw_in(frame, area, cell_aspect(area.width, area.height))
                    .map_err(io::Error::other)
            })?;
            let local = database.is_none() || refresh;
            let feed = match (database, refresh) {
                (Some(database), true) => {
                    LocalScanFeed::start_local_refresh(root, database, ntfs_mft)?
                }
                (Some(database), false) => LocalScanFeed::start_index(root, database)?,
                (None, _) => LocalScanFeed::start_ephemeral(root, ntfs_mft)?,
            };
            let workspace = Workspace {
                local: false,
                local_after_scan: local,
                local_scan: Some(feed),
                reconcile: index,
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                Some(app),
                options,
                Some((config, scope, palette)),
                Some((workspace, None, palette)),
                vim,
                fps.min(NonZeroU16::new(20).unwrap()),
            )
        },
    )
}

/// Open the existing index after displaying the local loading view.
pub struct LocalIndexAccess {
    pub file_actions: bool,
    pub trust_index: bool,
    pub cleanup_roots: Vec<PathBuf>,
    pub resolve: fn(&std::path::Path) -> Result<PathBuf, String>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Local indexed map launch options"
)]
pub fn run_local_existing(
    root: PathBuf,
    database: PathBuf,
    access: LocalIndexAccess,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    let vim = config.open(scope.clone())?.vim_bindings()?;
    let placeholder = LocalScanFeed::placeholder(&root)?;
    with_terminal_appearance(
        "the indexed disk map",
        "indexed_map",
        options.mouse,
        appearance.eligible(),
        |terminal, session| {
            let mut app = MapApp::shared(placeholder, options, renderer);
            app.set_vim(vim);
            app.set_config_available(true);
            app.input.set_types_available(true);
            app.input.set_workspace_available(false, false);
            terminal.try_draw(|frame| -> io::Result<()> {
                let area = frame.area();
                app.draw_in(frame, area, cell_aspect(area.width, area.height))
                    .map_err(io::Error::other)
            })?;
            let feed = LocalScanFeed::start_existing_index(root, database, access)?;
            let workspace = Workspace {
                local_scan: Some(feed),
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                Some(app),
                options,
                Some((config, scope, palette)),
                Some((workspace, None, palette)),
                vim,
                fps,
            )
        },
    )
}

/// Display a provisional direct-MFT directory without granting local actions.
/// The current direct source does not yet follow live changes.
#[expect(clippy::too_many_arguments, reason = "Direct map launch options")]
pub fn run_direct_appearance(
    client: Client,
    root: PathBuf,
    live: bool,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    let vim = config.open(scope.clone())?.vim_bindings()?;
    let placeholder = LocalScanFeed::placeholder(&root)?;
    with_terminal_appearance(
        "the direct MFT map",
        "direct_mft_map",
        options.mouse,
        appearance.eligible(),
        |terminal, session| {
            let mut app = MapApp::shared(placeholder, options, renderer);
            app.set_vim(vim);
            app.set_config_available(true);
            app.input.set_workspace_available(false, false);
            terminal.try_draw(|frame| -> io::Result<()> {
                let area = frame.area();
                app.draw_in(frame, area, cell_aspect(area.width, area.height))
                    .map_err(io::Error::other)
            })?;
            let feed = if client.is_in_process() && !live {
                LocalScanFeed::start_local_direct(client, root)?
            } else {
                LocalScanFeed::start_direct(client, root, live)?
            };
            let workspace = Workspace {
                local_scan: Some(feed),
                file_message: Some(
                    "Direct MFT data is provisional; notifications can be delayed or missed".into(),
                ),
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                Some(app),
                options,
                Some((config, scope, palette)),
                Some((workspace, None, palette)),
                vim,
                fps.min(NonZeroU16::new(20).unwrap()),
            )
        },
    )
}

/// Display only a newly admitted remote refresh before following committed data.
#[expect(clippy::too_many_arguments, reason = "Remote map launch options")]
pub fn run_remote_refresh(
    client: Client,
    root: PathBuf,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    trusted_cleanup_paths: Vec<PathBuf>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    run_remote_loading(
        client,
        root,
        RemoteLoading::Refresh,
        local_file_root,
        local_cleanup_root,
        trusted_cleanup_paths,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance,
    )
}

enum RemoteLoading {
    Refresh,
    Existing { canonical: PathBuf },
    Live { canonical: PathBuf },
}

/// Open the terminal before resolving an existing remote indexed directory.
#[expect(clippy::too_many_arguments, reason = "Remote map launch options")]
pub fn run_remote_existing(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    trusted_cleanup_paths: Vec<PathBuf>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    run_remote_loading(
        client,
        root,
        RemoteLoading::Existing { canonical },
        local_file_root,
        local_cleanup_root,
        trusted_cleanup_paths,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance,
    )
}

/// Display loading immediately while resolving the live server's indexed root.
#[expect(clippy::too_many_arguments, reason = "Remote map launch options")]
pub fn run_remote_live(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    trusted_cleanup_paths: Vec<PathBuf>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    run_remote_loading(
        client,
        root,
        RemoteLoading::Live { canonical },
        local_file_root,
        local_cleanup_root,
        trusted_cleanup_paths,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance,
    )
}

#[expect(clippy::too_many_arguments, reason = "Remote map launch options")]
fn run_remote_loading(
    client: Client,
    root: PathBuf,
    mode: RemoteLoading,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    mut trusted_cleanup_paths: Vec<PathBuf>,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    if (local_file_root.is_some()
        || local_cleanup_root.is_some()
        || !trusted_cleanup_paths.is_empty())
        && !client.local_endpoint()
    {
        return Err("local file actions require a loopback indexed endpoint".into());
    }
    if let Some(root) = local_cleanup_root
        && !trusted_cleanup_paths.contains(&root)
    {
        trusted_cleanup_paths.push(root);
    }
    let trusted_cleanup_roots = trusted_cleanup_paths
        .iter()
        .map(|root| crate::cleanup::NativeCleanupRoot::capture(root))
        .collect::<io::Result<Vec<_>>>()?;
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    let vim = config.open(scope.clone())?.vim_bindings()?;
    let placeholder = LocalScanFeed::placeholder(&root)?;
    with_terminal_appearance(
        "the indexed disk map",
        "indexed_map",
        options.mouse,
        appearance.eligible(),
        |terminal, session| {
            let mut app = MapApp::shared(placeholder, options, renderer);
            app.set_vim(vim);
            app.set_config_available(true);
            app.input.set_types_available(true);
            terminal.try_draw(|frame| -> io::Result<()> {
                let area = frame.area();
                app.draw_in(frame, area, cell_aspect(area.width, area.height))
                    .map_err(io::Error::other)
            })?;
            let feed = match mode {
                RemoteLoading::Refresh => {
                    LocalScanFeed::start_refresh_probe(client.clone(), root.clone())?
                }
                RemoteLoading::Existing { canonical } => LocalScanFeed::start_remote_existing(
                    client.clone(),
                    root.clone(),
                    canonical,
                    false,
                )?,
                RemoteLoading::Live { canonical } => LocalScanFeed::start_remote_existing(
                    client.clone(),
                    root.clone(),
                    canonical,
                    true,
                )?,
            };
            let workspace = Workspace {
                client: Some(client),
                local_scan: Some(feed),
                force_follow_root: Some(root),
                local_file_root,
                trusted_cleanup_roots,
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                Some(app),
                options,
                Some((config, scope, palette)),
                Some((workspace, None, palette)),
                vim,
                fps,
            )
        },
    )
}

/// Compatibility entry point for callers supplying an owned set of roots.
pub fn run_local_roots_configured(
    snapshots: Vec<Snapshot>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    run_roots_configured_at(
        &snapshots,
        options,
        renderer,
        config,
        scope,
        palette,
        DEFAULT_FPS,
        None,
    )
}

#[expect(clippy::too_many_arguments, reason = "Compatibility launch settings")]
pub fn run_local_configured_at(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    index: Option<Client>,
) -> Result<(), FrameError> {
    run_local_configured(
        snapshot, options, renderer, config, scope, palette, fps, index,
    )
}

pub fn run_map_configured(
    snapshots: Vec<Snapshot>,
    options: Options,
    config: Config,
    scope: Scope,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    run_map_configured_at(
        snapshots,
        options,
        config,
        scope,
        appearance,
        DEFAULT_FPS,
        None,
    )
}

pub fn run_map_configured_at(
    snapshots: Vec<Snapshot>,
    options: Options,
    config: Config,
    scope: Scope,
    appearance: crate::appearance::Appearance,
    fps: NonZeroU16,
    index: Option<Client>,
) -> Result<(), FrameError> {
    let palette = appearance.palette(&io::stdout());
    run_local_appearance(
        &snapshots,
        options,
        TerminalMapSource::new(palette),
        config,
        scope,
        palette,
        fps,
        index,
        appearance,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Launch options plus optional local cleanup provenance"
)]
fn configured_map(
    snapshots: &[Snapshot],
    mut options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    automatic: bool,
    local: Option<LocalCleanup>,
) -> Result<(), FrameError> {
    options.resolve_for_terminal();
    sync_options_theme(&mut options, palette);
    let vim = config.open(scope.clone())?.vim_bindings()?;
    with_terminal_appearance(
        "the disk map",
        "map",
        options.mouse,
        automatic,
        |terminal, session| {
            let mut app = MapApp::from_roots(snapshots, options, renderer)
                .ok_or("the disk map needs at least one root")?;
            app.set_vim(vim);
            app.set_config_available(true);
            app.input.set_types_available(true);
            app.input.set_workspace_available(true, false);
            let workspace = Workspace {
                local: local.is_some(),
                reconcile: local.and_then(|local| local.index),
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                Some(app),
                options,
                Some((config, scope, palette)),
                Some((workspace, None, palette)),
                vim,
                fps,
            )
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Same launch settings as the local map plus API root"
)]
pub fn run_indexed(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    run_indexed_with_local_files(
        client, root, canonical, None, options, renderer, config, scope, palette, fps,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Indexed map launch plus explicit local filesystem scope"
)]
pub fn run_indexed_with_local_files(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    run_indexed_inner(
        client,
        root,
        canonical,
        None,
        local_file_root,
        None,
        Vec::new(),
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        false,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Indexed launch includes local provenance and appearance"
)]
pub fn run_indexed_appearance(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    run_indexed_inner(
        client,
        root,
        canonical,
        None,
        local_file_root,
        None,
        Vec::new(),
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance.eligible(),
    )
}

/// Launch an indexed view with an explicit local cleanup provenance assertion.
#[expect(
    clippy::too_many_arguments,
    reason = "Indexed launch includes explicit cleanup provenance"
)]
pub fn run_indexed_appearance_with_local_cleanup(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    run_indexed_appearance_with_cleanup_roots(
        client,
        root,
        canonical,
        local_file_root,
        local_cleanup_root,
        Vec::new(),
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance,
    )
}

/// Launch an indexed view with separately asserted native source roots.
#[expect(
    clippy::too_many_arguments,
    reason = "Indexed launch includes explicit per-source cleanup provenance"
)]
pub fn run_indexed_appearance_with_cleanup_roots(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    trusted_cleanup_roots: Vec<PathBuf>,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    run_indexed_inner(
        client,
        root,
        canonical,
        None,
        local_file_root,
        local_cleanup_root,
        trusted_cleanup_roots,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance.eligible(),
    )
}

/// Launch an indexed view at a specific directory within its source root.
#[expect(
    clippy::too_many_arguments,
    reason = "Indexed launch settings and initial directory"
)]
pub fn run_local_indexed_paged_appearance(
    client: Client,
    initial: crate::api::LocalDirectory,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    trusted_cleanup_roots: Vec<PathBuf>,
    mut options: Options,
    mut renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    fps: NonZeroU16,
    appearance: crate::appearance::Appearance,
) -> Result<(), FrameError> {
    startup_appearance(&mut options, &mut renderer, &mut palette, appearance);
    run_indexed_inner(
        client,
        initial.source.path.clone(),
        initial.source.path.clone(),
        Some(initial),
        local_file_root,
        local_cleanup_root,
        trusted_cleanup_roots,
        options,
        renderer,
        config,
        scope,
        palette,
        fps,
        appearance.eligible(),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("the indexed root exceeds the full snapshot limit")]
pub struct IndexedMapLimit;

#[expect(
    clippy::too_many_arguments,
    reason = "Compatibility indexed launch settings"
)]
pub fn run_indexed_with_local_files_appearance(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    local_file_root: Option<PathBuf>,
    options: Options,
    config: Config,
    scope: Scope,
    appearance: crate::appearance::Appearance,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    let palette = appearance.palette(&io::stdout());
    run_indexed_appearance(
        client,
        root,
        canonical,
        local_file_root,
        options,
        TerminalMapSource::new(palette),
        config,
        scope,
        palette,
        fps,
        appearance,
    )
}

fn sync_options_theme(options: &mut Options, palette: TerminalPalette) {
    if options.theme != super::Theme::Monochrome {
        options.theme = if palette.depth == crate::palette::ColorDepth::Monochrome {
            super::Theme::Monochrome
        } else {
            palette.theme.into()
        };
    }
}

fn startup_appearance(
    options: &mut Options,
    renderer: &mut impl FrameSource,
    palette: &mut TerminalPalette,
    appearance: crate::appearance::Appearance,
) {
    options.resolve_for_terminal();
    #[cfg(windows)]
    {
        let theme = appearance.resolve_cli();
        renderer.set_theme(theme);
        palette.theme = theme;
    }
    #[cfg(not(windows))]
    let _ = (renderer, appearance);
    sync_options_theme(options, *palette);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Indexed terminal launch settings"
)]
fn run_indexed_inner(
    client: Client,
    root: PathBuf,
    canonical: PathBuf,
    initial_directory: Option<crate::api::LocalDirectory>,
    local_file_root: Option<PathBuf>,
    local_cleanup_root: Option<PathBuf>,
    trusted_cleanup_roots: Vec<PathBuf>,
    mut options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fps: NonZeroU16,
    automatic: bool,
) -> Result<(), FrameError> {
    options.resolve_for_terminal();
    sync_options_theme(&mut options, palette);
    if (local_file_root.is_some()
        || local_cleanup_root.is_some()
        || !trusted_cleanup_roots.is_empty())
        && !client.local_endpoint()
    {
        return Err("local file actions require a loopback indexed endpoint".into());
    }
    let mut authorized_paths = trusted_cleanup_roots;
    if let Some(root) = &local_cleanup_root
        && !authorized_paths.contains(root)
    {
        authorized_paths.push(root.clone());
    }
    let trusted_cleanup_roots = authorized_paths
        .iter()
        .map(|root| crate::cleanup::NativeCleanupRoot::capture(root))
        .collect::<io::Result<Vec<_>>>()?;
    let vim = config.open(scope.clone())?.vim_bindings()?;
    let name = if initial_directory.is_some() {
        "local indexed view".to_owned()
    } else {
        format!(
            "indexed view at {} (start the installed zdirstat daemon or zdirstat server)",
            client.endpoint()
        )
    };
    with_terminal_appearance(
        &name,
        "indexed_map",
        options.mouse,
        automatic,
        |terminal, session| {
            let initial = if initial_directory.is_none() {
                Some(LiveFeed::start_initial(
                    client.clone(),
                    root.clone(),
                    canonical.clone(),
                    frame_interval(fps),
                )?)
            } else {
                None
            };
            let start_feed = if initial_directory.is_none() {
                PagedFeed::start_live
            } else {
                PagedFeed::start_read_only
            };
            let feed = start_feed(
                client.clone(),
                crate::api::DirectoryRequest {
                    root,
                    directory: initial_directory
                        .as_ref()
                        .map(|initial| initial.directory.id),
                    after: None,
                    before: None,
                    limit: 256,
                    watermark: None,
                },
                Some(canonical),
                frame_interval(fps),
            )?;
            let workspace = Workspace {
                client: Some(client),
                initial_preview_feed: initial.is_some(),
                feed: initial,
                initial_local_directory: initial_directory,
                paged: Some(feed),
                local_file_root,
                trusted_cleanup_roots,
                ..Workspace::default()
            };
            event_loop(
                terminal,
                session,
                None,
                options,
                Some((config, scope, palette)),
                Some((workspace, Some(renderer), palette)),
                vim,
                fps,
            )
        },
    )
}

fn with_terminal(
    view: &str,
    pane: &'static str,
    mouse: bool,
    run: impl FnOnce(
        &mut Terminal<CrosstermBackend<io::Stdout>>,
        &mut Session,
    ) -> Result<(), FrameError>,
) -> Result<(), FrameError> {
    with_terminal_appearance(view, pane, mouse, false, run)
}

fn with_terminal_appearance(
    view: &str,
    pane: &'static str,
    mouse: bool,
    automatic: bool,
    run: impl FnOnce(
        &mut Terminal<CrosstermBackend<io::Stdout>>,
        &mut Session,
    ) -> Result<(), FrameError>,
) -> Result<(), FrameError> {
    let operation =
        telemetry::operation_with_attributes("tui.session", &[KeyValue::new("tui.pane", pane)]);
    let attached = operation.attach();
    let result = (|| {
        let (mut session, mut terminal) = measured("tui.startup", || {
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                return Err(io::Error::other(format!(
                    "{view} requires an interactive terminal"
                )));
            }
            let mut session = Session {
                automatic,
                #[cfg(not(windows))]
                raw: false,
                #[cfg(windows)]
                console: None,
                screen: false,
                mouse: false,
                #[cfg(unix)]
                paste: false,
                #[cfg(unix)]
                keyboard_active: false,
                #[cfg(unix)]
                focus: false,
            };
            #[cfg(windows)]
            {
                session.console = Some(super::console_modes::ConsoleModes::capture()?);
            }
            session.enter(mouse)?;
            let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            Ok((session, terminal))
        })?;
        let result = run(&mut terminal, &mut session);
        let restored = session.restore();
        result.and(restored.map_err(Into::into))
    })();
    drop(attached);
    operation.finish_result(&result);
    result
}

fn surface<R: FrameSource>(
    app: Option<&MapApp<'_, R>>,
    workspace: Option<&Workspace>,
    config_open: bool,
) -> &'static str {
    if config_open {
        return "config";
    }
    if let Some(workspace) = workspace {
        if workspace.review.is_some() {
            return "review";
        }
        if workspace.volume_open {
            return "volumes";
        }
        if workspace.candidates_open {
            return "candidates";
        }
        if workspace.search_open {
            return "search";
        }
    }
    app.map_or("map", |map| match map.context() {
        Context::Entries => "entries",
        Context::Details => "details",
        _ => match map.panels.focus() {
            super::panels::Pane::Map => "map",
            super::panels::Pane::Tree => "tree",
            super::panels::Pane::Types => "types",
        },
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "The active terminal session is needed for the editor handoff"
)]
fn event_loop<R: FrameSource>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    session: &mut Session,
    app: Option<MapApp<'_, R>>,
    options: Options,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    workspace: Option<(Workspace, Option<R>, TerminalPalette)>,
    vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    let mut reader = Some(MapInput::new(session.automatic)?);
    let result = event_loop_inner(
        terminal,
        session,
        &mut reader,
        app,
        options,
        configuration,
        workspace,
        vim,
        fps,
    );
    let finished = if let Some(reader) = &mut reader {
        reader.finish()
    } else {
        Ok(())
    };
    result.and(finished.map_err(Into::into))
}

fn begin_untrusted_reset<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live_state: &mut LiveView,
    token: (Revision, u64),
    dirty: &mut bool,
) {
    if workspace.gap_barrier != Some(token) {
        // Nothing saved before an irrecoverable gap proves continuity.
        workspace.trusted_cleanup_roots.clear();
        workspace.local_scan_authority = None;
        workspace.local_file_root = None;
        workspace.local = false;
        if let Some(feed) = &workspace.paged {
            feed.invalidate_interest();
        }
        workspace.mark_evidence.clear();
        workspace.quarantined_marks.clear();
        workspace.quarantine_all_marks = !workspace.selection.filesystem().is_empty();
        workspace.page_history = super::PagedHistory::default();
        if workspace.degraded_source.is_some() {
            workspace.saved_sources = saved_sources::SavedSources::default();
        }
        workspace.history_changes.clear();
        workspace.maps.clear();
        workspace.page_transition = None;
        workspace.page_seek = None;
        workspace.refresh_probe = None;
        workspace.refresh_page = None;
        workspace.refresh_blocked = None;
        workspace.search_seek = None;
        cancel_source_jump(workspace);
        if let Some(search) = &mut workspace.search {
            search.suspend_index();
        }
        workspace.search_source = None;
        workspace.search_revision = None;
        workspace.tree_requests.clear();
        workspace.tree_page = None;
        workspace.tree_rebuild_after = None;
        if let Some(search) = workspace.tree_search.take() {
            search.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(capture) = workspace.indexed_capture.take()
            && let Some(worker) = &mut workspace.type_worker
        {
            worker.cancel_indexed_capture(capture.generation);
        }
        if let Some(capture) = workspace.multi_capture.take()
            && let Some(generation) = capture.types_generation
            && let Some(worker) = &mut workspace.type_worker
        {
            worker.cancel_indexed_capture(generation);
        }
        workspace.type_worker = None;
        if let Some(modal) = &mut workspace.indexed_review {
            modal.host.invalidate_scope(&mut modal.input);
        }
        workspace.type_pending = None;
        workspace.type_cursors = None;
        workspace.type_failed = None;
        workspace.type_retry = None;
        workspace.remote_candidates = None;
        workspace.candidates = None;
        workspace.candidates_open = false;
        workspace.displayed_page = None;
        workspace.summary_job = None;
        workspace.summary_failed = None;
        workspace.summary_retry_at = None;
        workspace.invalidated_page_ids.clear();
        workspace.invalidated_group_selection = None;
        workspace.selection_generation = workspace.selection_generation.wrapping_add(1);
        workspace.flags_changed = true;
        if let Some(map) = app.as_mut() {
            map.state = super::MapState::new(&map.snapshot);
            let editor = map.tree.editor.take();
            let mut review = map.tree.review.take();
            if let Some(review) = &mut review {
                review.invalidate_scope();
            }
            map.tree = Default::default();
            map.tree.editor = editor;
            map.tree.review = review;
            map.remote_tree = None;
            if let Some(list) = &mut map.list {
                list.entries.clear();
                list.focus = 0;
            }
            map.invalidate_types_history();
            map.revision = None;
            map.reset_input();
        }
        live_state.snapshot = None;
        live_state.revision = None;
        workspace.degraded_generation = None;
        workspace.pending_page = if workspace.degraded_source.is_some() {
            workspace.paged.as_ref().and_then(|feed| {
                let (request, generation) = feed.fresh_root_after_quarantine()?;
                workspace.degraded_generation = Some(generation);
                Some(request)
            })
        } else {
            workspace.paged.as_ref().map(PagedFeed::reset_to_root)
        };
        workspace.page_loading = workspace.paged.is_some();
        workspace.file_message = Some(
            if workspace.degraded_source.is_some() && workspace.degraded_generation.is_none() {
                "Cannot start a fresh read-only root; restart the indexed view".into()
            } else {
                "Index history unavailable; reloading the root".into()
            },
        );
        workspace.gap_barrier = Some(token);
        *dirty = true;
    }
}

fn invalidate_stale_local_authority(workspace: &mut Workspace) {
    workspace.local_scan_authority = None;
    workspace.trusted_cleanup_roots.clear();
    workspace.mark_evidence.clear();
    workspace.quarantine_all_marks = !workspace.selection.filesystem().is_empty();
    workspace.flags_changed = true;
}

/// Fence an unprovable ancestry before processing any further input.
fn update_degraded_epoch<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live: &mut LiveView,
    dirty: &mut bool,
) -> Result<bool, FrameError> {
    let Some(map) = app.as_ref() else {
        return Ok(false);
    };
    let Some(revision) = map.revision else {
        return Ok(false);
    };
    if workspace.paged.is_none() || workspace.gap_barrier.is_some() {
        return Ok(false);
    }
    let source = map.snapshot.root().path.clone();
    let verified = paged_recovery::ancestry(&map.snapshot, map.state.root()).is_some();
    if !verified && workspace.degraded_source.as_ref() != Some(&source) {
        workspace.type_marks.quarantine_all()?;
        workspace.saved_sources = Default::default();
        if let Some(map) = app.as_mut() {
            map.panels.set_focus(super::panels::Pane::Map);
            map.reset_input();
        }
        workspace.degraded_source = Some(source);
        begin_untrusted_reset(workspace, app, live, (revision, u64::MAX - 1), dirty);
        return Ok(true);
    }
    // Stay read-only for the rest of this session. A later matching identity
    // cannot restore authorization lost during this epoch.
    Ok(false)
}

/// Capture only identities that were actually visible when marked, or whose
/// post-images were delivered by ordered replay. Never recover an old mark by
/// querying the latest index at its path.
fn sync_paged_interests<R: FrameSource>(workspace: &mut Workspace, map: &MapApp<'_, R>) {
    let (Some(feed), Some(frame), Some(revision)) =
        (&workspace.paged, &workspace.displayed_page, map.revision)
    else {
        return;
    };
    if frame.page.watermark != revision || workspace.gap_barrier.is_some() {
        return;
    }
    let root = map.snapshot.root();
    let marks = workspace.selection.filesystem();
    if workspace.degraded_source.as_ref() == Some(&root.path) {
        // No previous path identity can authorize an action in this epoch.
        // Empty interests let the worker advance the read-only stream while
        // the terminal keeps all old marks quarantined.
        workspace.interest_blocked = true;
        workspace.file_message =
            Some("Directory identity unavailable; read-only view · F3 unavailable marks".into());
        let _ = feed.update_interest(
            root.path.clone(),
            revision,
            frame.request.clone(),
            Vec::new(),
            marks
                .len()
                .saturating_add(workspace.type_marks.len())
                .saturating_add(1),
            true,
        );
        return;
    }
    if marks.is_empty() {
        workspace.mark_evidence.clear();
        workspace.quarantined_marks.clear();
        workspace.quarantine_all_marks = false;
    } else if marks.len() > super::paged_projection::MAX_TRACKED {
        workspace.mark_evidence.clear();
        workspace.quarantined_marks.clear();
        workspace.quarantine_all_marks = true;
    } else {
        let paths: HashSet<_> = marks.iter().map(|mark| mark.path()).collect();
        workspace
            .mark_evidence
            .retain(|path, _| paths.contains(path.as_path()));
        workspace
            .quarantined_marks
            .retain(|path| paths.contains(path.as_path()));
    }
    let changes = &workspace.paged_view.identity_changes;
    for mark in marks.iter().filter(|mark| mark.source_root() == root.path) {
        if workspace.quarantine_all_marks || workspace.quarantined_marks.contains(mark.path()) {
            continue;
        }
        if let Some((old_revision, old)) = workspace.mark_evidence.get(mark.path()).cloned() {
            if changes.iter().any(|change| {
                change.id == old.id
                    && (change.disappeared || change.replaced || change.moved || change.unresolved)
            }) {
                workspace.mark_evidence.remove(mark.path());
                workspace
                    .quarantined_marks
                    .insert(mark.path().to_path_buf());
            } else if old_revision != revision {
                let current = workspace
                    .paged_view
                    .interest_evidence
                    .as_ref()
                    .filter(|(at, _)| *at == revision)
                    .and_then(|(_, entries)| entries.iter().find(|entry| entry.id == old.id))
                    .filter(|entry| entry.path == old.path && mark.matches(entry));
                if let Some(entry) = current {
                    workspace
                        .mark_evidence
                        .insert(mark.path().to_path_buf(), (revision, entry.clone()));
                } else {
                    workspace.mark_evidence.remove(mark.path());
                    workspace
                        .quarantined_marks
                        .insert(mark.path().to_path_buf());
                }
            }
        } else {
            let entry = workspace
                .flags_changed
                .then(|| map.active_entry())
                .flatten()
                .filter(|entry| entry.path == mark.path() && mark.matches(entry))
                .filter(|_| mark.indexed_evidence(root).is_some());
            if let Some(entry) = entry {
                workspace
                    .mark_evidence
                    .insert(mark.path().to_path_buf(), (revision, entry.clone()));
            } else {
                workspace
                    .quarantined_marks
                    .insert(mark.path().to_path_buf());
            }
        }
        if workspace.mark_evidence.len() + workspace.quarantined_marks.len()
            > super::paged_projection::MAX_TRACKED
        {
            workspace.mark_evidence.clear();
            workspace.quarantined_marks.clear();
            workspace.quarantine_all_marks = true;
            break;
        }
    }
    let mut entries: Vec<_> = marks
        .iter()
        .filter(|mark| mark.source_root() == root.path)
        .filter_map(|mark| workspace.mark_evidence.get(mark.path()))
        .map(|(_, entry)| entry.clone())
        .collect();
    let history_interests =
        match workspace
            .page_history
            .view_interests_at(&map.state, &map.snapshot, revision)
        {
            Ok(entries) => Some(entries),
            Err(_) => {
                workspace.page_history = super::PagedHistory::default();
                workspace.history_changes.clear();
                workspace.file_message =
                    Some("Older map history is unavailable; cleared unverified pages".into());
                workspace
                    .page_history
                    .view_interests_at(&map.state, &map.snapshot, revision)
                    .ok()
            }
        };
    let valid_history = history_interests.is_some();
    if let Some(history) = history_interests {
        entries.extend(history);
    }
    // Retain original parent identities so a vanished browse directory can
    // recover only to an ancestor proven by ordered reducer postimages.
    let ancestors = paged_recovery::ancestry(&map.snapshot, map.state.root());
    let valid_ancestry = ancestors.is_some();
    if let Some(ancestors) = ancestors {
        entries.extend(ancestors);
    }
    let valid_tree = match map.remote_tree.as_ref() {
        Some(_) if workspace.tree_rebuild_after.is_some() => true,
        Some(tree) if tree.revision() == revision => match tree.cursor_interests() {
            Ok(cursor) => {
                entries.extend(cursor);
                true
            }
            Err(_) => false,
        },
        Some(_) => false,
        None => true,
    };
    entries.sort_by_key(|entry| entry.id);
    let consistent = entries
        .windows(2)
        .all(|pair| pair[0].id != pair[1].id || pair[0] == pair[1]);
    entries.dedup_by_key(|entry| entry.id);
    let within_limit = entries.len() <= super::paged_projection::MAX_TRACKED;
    if !within_limit {
        entries.clear();
    }
    let unresolved = if workspace.quarantine_all_marks {
        marks.len()
    } else {
        marks
            .iter()
            .filter(|mark| {
                mark.source_root() == root.path && workspace.quarantined_marks.contains(mark.path())
            })
            .count()
    };
    if unresolved > 0 {
        workspace.file_message = Some(format!(
            "{unresolved} marked path(s) have unresolved history; unmark before review"
        ));
        if let Some(capture) = workspace.indexed_capture.take()
            && let Some(worker) = &mut workspace.type_worker
        {
            worker.cancel_indexed_capture(capture.generation);
        }
        if let Some(modal) = &mut workspace.indexed_review {
            modal.host.invalidate_scope(&mut modal.input);
        }
    } else if !valid_ancestry {
        workspace.file_message = Some(
            "Directory identity unavailable; live updates paused. For a local path, reopen with zdirstat --tui PATH".into(),
        );
    } else if !valid_tree || !consistent || !valid_history || !within_limit {
        workspace.file_message =
            Some("Displayed identity evidence is unavailable; waiting for a safe refresh".into());
    }
    let valid = valid_tree && consistent && valid_history && valid_ancestry && within_limit;
    workspace.interest_blocked = !valid;
    let _ = feed.update_interest(
        root.path.clone(),
        revision,
        frame.request.clone(),
        entries,
        unresolved + usize::from(!valid),
        valid,
    );
}

fn install_snapshot_limit_fallback<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live_state: &mut LiveView,
    paged: PagedFeed,
    dirty: &mut bool,
) {
    drop(workspace.feed.take());
    workspace.paged = Some(paged);
    let token = (live_state.revision.unwrap_or(Revision(0)), u64::MAX);
    begin_untrusted_reset(workspace, app, live_state, token, dirty);
    live_state.snapshot_limit = false;
}

fn local_initial_page_matches(
    initial: &crate::api::LocalDirectory,
    frame: &paged_live::PagedSnapshot,
) -> bool {
    let same_revision = initial.revision == frame.page.watermark;
    let same = |before: &crate::snapshot::Entry, after: &crate::snapshot::Entry| {
        !before.stale
            && !after.stale
            && before.id == after.id
            && before.path == after.path
            && before.kind == after.kind
            && before.object == after.object
            && (before.object.is_some() || same_revision)
            && before
                .created_at
                .is_none_or(|created| after.created_at == Some(created))
    };
    frame.page.watermark >= initial.revision
        && (!initial.require_exact_revision || same_revision)
        && same(&initial.source, frame.snapshot.root())
        && same(&initial.directory, &frame.page.directory.entry)
}

fn finish_initial_preview<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live_state: &mut LiveView,
    next: &PagedView,
) {
    if !workspace.initial_preview_feed || next.frame.is_none() {
        return;
    }
    workspace.initial_preview_feed = false;
    drop(workspace.feed.take());
    if let (Some(map), Some(frame)) = (app, &next.frame)
        && map.revision.is_none()
    {
        map.replace_snapshot(Arc::new(frame.snapshot.clone()));
        map.revision = Some(frame.page.watermark);
    }
    *live_state = LiveView::default();
}

fn accept_paged_view<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live_state: &mut LiveView,
    next: PagedView,
    pane: &'static str,
    dirty: &mut bool,
) -> Result<bool, FrameError> {
    if workspace.degraded_source.is_some()
        && workspace.gap_barrier.is_none()
        && matches!(
            workspace.page_transition,
            Some(PageTransition::ReadOnlyBrowse { .. })
        )
        && next.problem.is_some()
    {
        let revision = next
            .observed
            .or_else(|| app.as_ref().and_then(|map| map.revision))
            .unwrap_or(Revision(0));
        begin_untrusted_reset(
            workspace,
            app,
            live_state,
            (revision, next.transition_epoch),
            dirty,
        );
        workspace.paged_view = next;
        return Ok(true);
    }
    if workspace.degraded_source.is_some()
        && workspace.gap_barrier.is_none()
        && let (Some(before), Some(after)) =
            (app.as_ref().and_then(|map| map.revision), next.observed)
        && after > before
    {
        workspace.type_marks.quarantine_all()?;
        let token = (after, next.transition_epoch);
        begin_untrusted_reset(workspace, app, live_state, token, dirty);
        if let (Some(feed), Some(revision)) = (&workspace.paged, next.transition_revision) {
            feed.acknowledge_identities(revision, next.transition_epoch);
        }
        workspace.paged_view = next;
        return Ok(true);
    }
    if next.identity_changes.iter().any(|change| change.unresolved)
        && let Some(revision) = next.transition_revision
    {
        let token = (revision, next.transition_epoch);
        begin_untrusted_reset(workspace, app, live_state, token, dirty);
        if let Some(feed) = &workspace.paged {
            feed.acknowledge_identities(revision, next.transition_epoch);
        }
        workspace.paged_view = next;
        return Ok(true);
    }
    let recovery_pending = matches!(
        workspace.page_transition,
        Some(PageTransition::Recover { .. })
    );
    let recover_root = !recovery_pending
        && !next.identity_changes.is_empty()
        && app.as_ref().is_some_and(|map| {
            paged_recovery::affected(&map.snapshot, map.state.root(), &next.identity_changes)
        });
    if !recover_root
        && !recovery_pending
        && !next.identity_changes.is_empty()
        && let Some(map) = app.as_mut()
        && let Some(tree) = &mut map.remote_tree
        && !tree.invalidate_identities(&next.identity_changes)
        && let Some(revision) = next.transition_revision
    {
        let browse = map.snapshot.entry(map.state.browse_root());
        let invalid_root = next.identity_changes.iter().any(|change| {
            (change.disappeared || change.replaced || change.moved || change.unresolved)
                && (change.id == map.state.browse_root()
                    || browse.is_some_and(|root| {
                        map.snapshot
                            .entry(change.id)
                            .is_some_and(|entry| root.path.starts_with(&entry.path))
                    }))
        });
        if invalid_root {
            begin_untrusted_reset(
                workspace,
                app,
                live_state,
                (revision, next.transition_epoch),
                dirty,
            );
            if let Some(feed) = &workspace.paged {
                feed.acknowledge_identities(revision, next.transition_epoch);
            }
            workspace.paged_view = next;
            return Ok(true);
        }
        workspace.tree_rebuild_after = Some(
            workspace
                .tree_rebuild_after
                .map_or(revision, |old| old.max(revision)),
        );
        workspace.tree_requests.clear();
        workspace.tree_page = None;
        if let Some(search) = workspace.tree_search.take() {
            search.cancel.store(true, Ordering::Relaxed);
        }
        *dirty = true;
    }
    if let Some(map) = app.as_mut()
        && let Some(crate::map::TileId::Entry(selected)) = map.state.selection()
        && workspace.invalidated_page_ids.contains(&selected)
    {
        if let Some((group, members)) = map.state.group()
            && members.contains(&selected)
        {
            workspace.invalidated_group_selection = Some((group, members.to_vec(), selected));
        }
        map.state.clear_selection();
        *dirty = true;
    }
    for change in &next.identity_changes {
        if let Some(existing) = workspace
            .history_changes
            .iter_mut()
            .find(|old| old.id == change.id)
        {
            existing.disappeared |= change.disappeared;
            existing.replaced |= change.replaced;
            existing.moved |= change.moved;
            existing.unresolved |= change.unresolved;
        } else {
            workspace.history_changes.push(change.clone());
        }
    }
    if workspace.history_changes.len() > super::paged_projection::MAX_TRACKED {
        workspace.page_history = super::PagedHistory::default();
        workspace.history_changes.clear();
        workspace.file_message =
            Some("Map history exceeded its evidence limit; older pages were cleared".into());
    }
    if !next.identity_changes.is_empty()
        && let Some(map) = app.as_mut()
    {
        workspace.invalidated_page_ids.extend(
            next.identity_changes
                .iter()
                .filter(|change| {
                    change.disappeared || change.replaced || change.moved || change.unresolved
                })
                .map(|change| change.id),
        );
        if let Some(crate::map::TileId::Entry(selected)) = map.state.selection()
            && next.identity_changes.iter().any(|change| {
                change.id == selected
                    && (change.disappeared || change.replaced || change.moved || change.unresolved)
            })
        {
            if let Some((group, members)) = map.state.group()
                && members.contains(&selected)
            {
                workspace.invalidated_group_selection = Some((group, members.to_vec(), selected));
            }
            map.state.clear_selection();
            *dirty = true;
        }
    }
    if recover_root && let Some(revision) = next.transition_revision {
        let target = app.as_ref().and_then(|map| {
            let chain = paged_recovery::ancestry(&map.snapshot, map.state.root())?;
            let (_, entries) = next
                .interest_evidence
                .as_ref()
                .filter(|(at, _)| *at == revision)?;
            let target = paged_recovery::nearest_survivor(
                &chain,
                entries,
                &next.identity_changes,
                &workspace.invalidated_page_ids,
            )?;
            Some((target, chain, map.state.root(), map.state.browse_root()))
        });
        if let Some((target, chain, from_root, from_browse)) = target
            && let Some(feed) = &workspace.paged
        {
            // Quarantine any marked path at or under an invalidated ancestor
            // before acknowledging and requesting a new page.
            let invalid_paths: Vec<_> = app
                .as_ref()
                .into_iter()
                .flat_map(|map| {
                    next.identity_changes.iter().filter_map(|change| {
                        (change.disappeared || change.replaced || change.moved || change.unresolved)
                            .then(|| {
                                map.snapshot
                                    .entry(change.id)
                                    .map(|entry| entry.path.clone())
                            })
                            .flatten()
                    })
                })
                .collect();
            let invalid_marks: Vec<_> = workspace
                .mark_evidence
                .iter()
                .filter(|(path, (_, entry))| {
                    workspace.invalidated_page_ids.contains(&entry.id)
                        || invalid_paths
                            .iter()
                            .any(|invalid| path.starts_with(invalid))
                })
                .map(|(path, _)| path.clone())
                .collect();
            for path in invalid_marks {
                workspace.mark_evidence.remove(&path);
                workspace.quarantined_marks.insert(path);
            }
            workspace.summary_job = None;
            if let Some(map) = app.as_mut() {
                map.invalidate_types_history();
            }
            if let Some(modal) = &mut workspace.indexed_review {
                modal.host.invalidate_scope(&mut modal.input);
            }
            workspace.page_seek = None;
            workspace.refresh_probe = None;
            workspace.refresh_page = None;
            workspace.refresh_blocked = None;
            let request = crate::api::DirectoryRequest {
                root: chain.last().expect("ancestry has root").path.clone(),
                directory: Some(target.id),
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            };
            feed.acknowledge_identities(revision, next.transition_epoch);
            feed.navigate(request.clone());
            workspace.pending_page = Some(request);
            workspace.page_transition = Some(PageTransition::Recover {
                target,
                chain,
                revision,
                from_root,
                from_browse,
            });
            workspace.page_loading = true;
            workspace.file_message = Some("Recovering to a surviving directory...".into());
            workspace.paged_view = next;
            *dirty = true;
            return Ok(true);
        }
        begin_untrusted_reset(
            workspace,
            app,
            live_state,
            (revision, next.transition_epoch),
            dirty,
        );
        if let Some(feed) = &workspace.paged {
            feed.acknowledge_identities(revision, next.transition_epoch);
        }
        workspace.paged_view = next;
        return Ok(true);
    }
    if !next.identity_changes.is_empty()
        && let (Some(feed), Some(revision)) = (&workspace.paged, next.transition_revision)
    {
        feed.acknowledge_identities(revision, next.transition_epoch);
    }
    let degraded_baseline =
        if workspace.degraded_source.is_some() && workspace.gap_barrier.is_some() {
            workspace.degraded_generation.is_some()
                && next.fresh_root_generation == workspace.degraded_generation
                && next.identity_changes.is_empty()
                && next.transition_revision.is_none()
                && next.frame.as_ref().is_some_and(|frame| {
                    workspace.pending_page.as_ref() == Some(&frame.request)
                        && next.observed == Some(frame.page.watermark)
                        && workspace
                            .gap_barrier
                            .is_some_and(|(minimum, _)| frame.page.watermark >= minimum)
                })
        } else {
            false
        };
    if workspace.degraded_source.is_some() && workspace.gap_barrier.is_some() && !degraded_baseline
    {
        workspace.paged_view = next;
        return Ok(true);
    }
    let changed_frame = degraded_baseline
        || match (&workspace.paged_view.frame, &next.frame) {
            (Some(old), Some(new)) => !Arc::ptr_eq(old, new),
            (None, None) => false,
            _ => true,
        };
    if changed_frame
        && let Some(frame) = &next.frame
        && workspace.page_seek.is_none()
        && workspace.refresh_probe.is_none()
        && workspace
            .pending_page
            .as_ref()
            .is_none_or(|request| request == &frame.request)
    {
        let snapshot = Arc::new(frame.snapshot.clone());
        if workspace.gap_barrier.is_some()
            && let Some(map) = &mut *app
        {
            // A resnapshot is a new baseline, even if the former scan root's
            // ID was reused or replaced while history was unavailable.
            map.state = super::MapState::new(&snapshot);
            map.replace_paged_snapshot(Arc::clone(&snapshot));
        }
        let transition = workspace.page_transition.take();
        if transition.is_some() {
            workspace.refresh_page = None;
            workspace.refresh_blocked = None;
        }
        if transition.is_none()
            && let Some(map) = &mut *app
            && map.revision != Some(frame.page.watermark)
        {
            use super::paged_refresh::{PagedRefresh, RefreshDecision, SelectionEvidence};
            let pending = workspace.refresh_page.take();
            let plan = pending.as_ref().map(|pending| &pending.plan);
            let owned_plan = if plan.is_none() {
                PagedRefresh::capture(&map.state, &map.snapshot, frame.page.watermark).map(
                    |mut plan| {
                        if map.state.selection().is_none()
                            && let Some((group, members, selected)) =
                                &workspace.invalidated_group_selection
                            && map.state.group().is_some_and(|(id, current)| {
                                id == *group && current == members.as_slice()
                            })
                        {
                            plan.set_group_fallback_pivot(*selected);
                        }
                        plan
                    },
                )
            } else {
                None
            };
            let plan = plan.or(owned_plan.as_ref());
            let evidence = pending
                .as_ref()
                .map_or(SelectionEvidence::Unchecked, |pending| {
                    SelectionEvidence::Found {
                        revision: frame.page.watermark,
                        entry: &pending.entry,
                    }
                });
            let decision = plan
                .filter(|plan| plan.still_matches(&map.state, &map.snapshot))
                .map(|plan| {
                    plan.decide_with_invalidated(&snapshot, frame.page.watermark, evidence, |id| {
                        workspace.invalidated_page_ids.contains(&id)
                    })
                });
            match decision {
                Some(RefreshDecision::Apply) => {
                    workspace.refresh_blocked = None;
                    map.replace_paged_snapshot(Arc::clone(&snapshot))
                }
                Some(RefreshDecision::ApplyWithoutSelection) => {
                    workspace.refresh_blocked = None;
                    map.state.clear_selection();
                    map.replace_paged_snapshot(Arc::clone(&snapshot));
                }
                Some(RefreshDecision::ApplyOutsideGroup { selection }) => {
                    workspace.refresh_blocked = None;
                    map.state.leave_group_for_refresh(selection);
                    map.replace_paged_snapshot(Arc::clone(&snapshot));
                }
                Some(RefreshDecision::Seek {
                    directory,
                    selection,
                }) if pending.is_none() => {
                    if let (Some(plan), Some(client)) = (owned_plan, workspace.client.clone()) {
                        let root = frame.snapshot.root().path.clone();
                        let revision = frame.page.watermark;
                        workspace.refresh_probe = Some(RefreshProbeJob {
                            plan,
                            candidate: Arc::clone(frame),
                            job: Job::start(move || {
                                tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .map_err(|error| error.to_string())
                                    .and_then(|runtime| {
                                        runtime
                                            .block_on(paged_live::refresh_probe(
                                                &client, &root, directory, selection, revision,
                                            ))
                                            .map_err(|error| error.to_string())
                                    })
                            })?,
                        });
                        workspace.file_message = Some("Locating the selected path…".into());
                    }
                    workspace.paged_view = next;
                    *dirty = true;
                    return Ok(true);
                }
                Some(RefreshDecision::Unavailable) => {
                    workspace.file_message =
                        Some("Indexed view cannot yet restore this group or root".into());
                    workspace.refresh_blocked = pending.map(|pending| pending.plan).or(owned_plan);
                    workspace.pending_page = None;
                    workspace.paged_view = next;
                    *dirty = true;
                    return Ok(true);
                }
                _ => {
                    workspace.file_message =
                        Some("Indexed view changed; refreshing selection…".into());
                    if let Some(feed) = &workspace.paged {
                        feed.refresh();
                    }
                    workspace.paged_view = next;
                    *dirty = true;
                    return Ok(true);
                }
            }
        }
        let result = match (transition.clone(), &mut *app) {
            (Some(transition), Some(map)) => {
                let current = map.shared_snapshot();
                let result = match transition.clone() {
                    PageTransition::Install {
                        directory,
                        revision,
                        promote: true,
                    } => workspace.page_history.install_promoted(
                        &mut map.state,
                        &current,
                        &snapshot,
                        directory,
                        revision,
                        frame.page.watermark,
                    ),
                    PageTransition::Install {
                        directory,
                        revision,
                        promote: false,
                    } => workspace.page_history.install(
                        &mut map.state,
                        &current,
                        &snapshot,
                        directory,
                        revision,
                        frame.page.watermark,
                    ),
                    PageTransition::ReadOnlyBrowse {
                        directory,
                        ref source,
                        from,
                        revision,
                    } => {
                        let valid = workspace.degraded_source.as_ref() == Some(source)
                            && map.state.root() == from
                            && map.revision == Some(revision)
                            && frame.page.watermark == revision
                            && next.observed == Some(revision)
                            && next.identity_changes.is_empty()
                            && next.transition_revision.is_none()
                            && workspace.pending_page.as_ref() == Some(&frame.request)
                            && frame.snapshot.root().path == *source
                            && frame.page.directory.entry.id == directory;
                        if valid
                            && (directory == from
                                || map.state.install_untrusted_page(&snapshot, directory))
                        {
                            Ok(())
                        } else {
                            Err(super::HistoryError::InvalidFallback)
                        }
                    }
                    PageTransition::Recover {
                        ref target,
                        ref chain,
                        revision,
                        from_root,
                        from_browse,
                    } => {
                        let evidence = next
                            .interest_evidence
                            .as_ref()
                            .filter(|(at, _)| *at == frame.page.watermark);
                        let proven = frame.page.watermark >= revision
                            && next.observed == Some(frame.page.watermark)
                            && evidence
                                .and_then(|(_, entries)| {
                                    paged_recovery::nearest_survivor(
                                        chain,
                                        entries,
                                        &next.identity_changes,
                                        &workspace.invalidated_page_ids,
                                    )
                                })
                                .is_some_and(|entry| entry.id == target.id)
                            && map.state.root() == from_root
                            && map.state.browse_root() == from_browse;
                        if proven
                            && map.state.recover_ancestor(
                                &current,
                                &snapshot,
                                target,
                                &workspace.invalidated_page_ids,
                            )
                        {
                            Ok(())
                        } else {
                            Err(super::HistoryError::InvalidFallback)
                        }
                    }
                    PageTransition::Restore { direction, target } => {
                        workspace.page_history.restore(
                            &mut map.state,
                            &current,
                            &snapshot,
                            direction,
                            &target,
                            frame.page.watermark,
                        )
                    }
                    PageTransition::Search {
                        revision,
                        ref entry,
                    } => {
                        if frame.page.watermark != revision {
                            Err(super::HistoryError::StaleRevision)
                        } else if !snapshot.entry(entry.id).is_some_and(|candidate| {
                            candidate.path == entry.path
                                && candidate.kind == entry.kind
                                && candidate.object == entry.object
                                && candidate.created_at == entry.created_at
                        }) {
                            Err(super::HistoryError::MissingEntry(entry.id))
                        } else {
                            workspace.page_history.install(
                                &mut map.state,
                                &current,
                                &snapshot,
                                entry.parent.unwrap_or(entry.id),
                                revision,
                                frame.page.watermark,
                            )
                        }
                    }
                };
                if result.is_ok() {
                    map.replace_paged_snapshot(Arc::clone(&snapshot));
                    if let PageTransition::Search { entry, .. } = transition {
                        map.jump(entry.id);
                    }
                }
                result
            }
            (None, _) => Ok(()),
            (Some(_), None) => Err(super::HistoryError::Empty),
        };
        match result {
            Ok(()) => {
                if let Some(before) = app.as_ref().and_then(|map| map.revision)
                    && before != frame.page.watermark
                {
                    let evidence = next
                        .interest_evidence
                        .as_ref()
                        .filter(|(at, _)| *at == frame.page.watermark);
                    if let Some((revision, entries)) = evidence {
                        let removed = workspace.page_history.advance_interests(
                            before,
                            *revision,
                            entries,
                            &workspace.history_changes,
                        );
                        if removed > 0 {
                            workspace.file_message = Some("Changed map history was cleared".into());
                        }
                    } else {
                        workspace.page_history = super::PagedHistory::default();
                        workspace.file_message =
                            Some("Map history could not be verified and was cleared".into());
                    }
                    workspace.history_changes.clear();
                }
                workspace.page_history.set_cursor(super::HistoryCursor {
                    after: frame.effective_request.after,
                    before: frame.effective_request.before,
                });
                live_state.snapshot = Some(snapshot);
                live_state.revision = Some(frame.page.watermark);
                workspace.displayed_page = Some(Arc::clone(frame));
                workspace.invalidated_page_ids.clear();
                workspace.invalidated_group_selection = None;
                if workspace.gap_barrier.is_some()
                    && let (Some(search), Some(client)) = (&mut workspace.search, &workspace.client)
                {
                    let root = frame.snapshot.root();
                    match paged_live::PagedSearchBackend::new(
                        client.clone(),
                        root,
                        root,
                        frame.page.watermark,
                    )
                    .and_then(|backend| {
                        search
                            .rebind_index(Box::new(backend), root.path.clone())
                            .map_err(|error| crate::query::Error::Source(Box::new(error)))
                    }) {
                        Ok(()) => workspace.search_revision = Some(frame.page.watermark),
                        Err(error) => {
                            workspace.file_message =
                                Some(format!("Search remains unavailable: {error}"))
                        }
                    }
                }
                workspace.gap_barrier = None;
                workspace.degraded_generation = None;
                workspace.page_loading = false;
                workspace.pending_page = None;
                if workspace.file_message.as_deref() == Some("Loading indexed directory…") {
                    workspace.file_message = None;
                }
            }
            Err(super::HistoryError::MissingEntry(id))
                if matches!(&transition, Some(PageTransition::Restore { target, .. }) if target.selection == Some(id))
                    && let (Some(PageTransition::Restore { target, .. }), Some(client)) =
                        (&transition, workspace.client.clone()) =>
            {
                let root = frame.snapshot.root().path.clone();
                let directory = target.directory;
                let revision = target.revision;
                workspace.page_transition = transition;
                let candidate = Arc::clone(frame);
                workspace.page_seek = Some(PageSeek {
                    candidate,
                    job: Job::start(move || {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|error| error.to_string())
                            .and_then(|runtime| {
                                runtime
                                    .block_on(paged_live::seek_child(
                                        &client, &root, directory, id, revision,
                                    ))
                                    .map_err(|error| error.to_string())
                            })
                    })?,
                });
                workspace.file_message = Some("Locating saved selection…".into());
            }
            Err(error)
                if matches!(
                    &transition,
                    Some(PageTransition::Recover { .. } | PageTransition::ReadOnlyBrowse { .. })
                ) =>
            {
                let revision = next.observed.unwrap_or(frame.page.watermark);
                begin_untrusted_reset(
                    workspace,
                    app,
                    live_state,
                    (revision, next.transition_epoch),
                    dirty,
                );
                workspace.file_message = Some(format!(
                    "Ancestor identity changed; reloading root ({error:?})"
                ));
            }
            Err(error) => {
                workspace.file_message =
                    Some(format!("Page changed; retry navigation ({error:?})"));
                if let (Some(feed), Some(current)) = (&workspace.paged, &workspace.displayed_page) {
                    let request = current.effective_request.clone();
                    feed.navigate(request.clone());
                    workspace.pending_page = Some(request);
                    workspace.page_loading = true;
                } else {
                    workspace.pending_page = None;
                    workspace.page_loading = false;
                }
            }
        }
    }
    live_state.connected = next.connected;
    live_state.catching_up = next.refreshing;
    live_state.problem = next.problem.clone();
    live_state.refresh_problem = next.refresh_problem.clone();
    live_state.progress = next.progress.clone();
    workspace.paged_view = next;
    metrics::invalidate(dirty, pane);
    Ok(false)
}

fn poll_refresh_probe<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live_state: &mut LiveView,
    dirty: &mut bool,
) -> Result<(), FrameError> {
    if let Some(probe) = &workspace.refresh_probe
        && let Some(result) = probe.job.poll()?
    {
        let probe = workspace
            .refresh_probe
            .take()
            .expect("polled refresh probe");
        if workspace.page_transition.is_some() {
            // Its frame may have arrived while the probe was pending.
            if let Some(feed) = &workspace.paged {
                feed.refresh();
            }
        } else if let Some(map) = &mut *app
            && probe.plan.still_matches(&map.state, &map.snapshot)
            && let Ok(resolved) = result
        {
            use super::paged_refresh::{RefreshDecision, SelectionEvidence};
            let revision = probe.candidate.page.watermark;
            let evidence = resolved
                .entry
                .as_ref()
                .map_or(SelectionEvidence::Missing { revision }, |entry| {
                    SelectionEvidence::Found { revision, entry }
                });
            match probe
                .plan
                .decide(&probe.candidate.snapshot, revision, evidence)
            {
                RefreshDecision::ApplyWithoutSelection => {
                    map.state.clear_selection();
                    let snapshot = Arc::new(probe.candidate.snapshot.clone());
                    map.replace_paged_snapshot(Arc::clone(&snapshot));
                    live_state.snapshot = Some(snapshot);
                    live_state.revision = Some(revision);
                    workspace.page_history.set_cursor(super::HistoryCursor {
                        after: probe.candidate.effective_request.after,
                        before: probe.candidate.effective_request.before,
                    });
                    workspace.displayed_page = Some(probe.candidate);
                    workspace.file_message = None;
                    if workspace
                        .paged_view
                        .frame
                        .as_ref()
                        .is_some_and(|frame| frame.page.watermark.0 > revision.0)
                        && let Some(feed) = &workspace.paged
                    {
                        feed.refresh();
                    }
                }
                RefreshDecision::Seek { .. } => {
                    if let (Some(entry), Some(request), Some(feed)) =
                        (resolved.entry, resolved.request, &workspace.paged)
                    {
                        feed.navigate(request.clone());
                        workspace.pending_page = Some(request);
                        workspace.refresh_page = Some(RefreshPage {
                            plan: probe.plan,
                            entry,
                        });
                    }
                }
                _ => {}
            }
        } else if let Some(feed) = &workspace.paged {
            feed.refresh();
        }
        *dirty = true;
    }
    Ok(())
}

fn poll_page_seek<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live_state: &mut LiveView,
    dirty: &mut bool,
) -> Result<(), FrameError> {
    if let Some(seek) = &workspace.page_seek
        && let Some(result) = seek.job.poll()?
    {
        let candidate = Arc::clone(&seek.candidate);
        workspace.page_seek = None;
        let mut restored = false;
        if matches!(&result, Ok(paged_live::SeekResult::Missing))
            && let Some(PageTransition::Restore { direction, target }) = &workspace.page_transition
            && let Some(map) = &mut *app
        {
            let current = map.shared_snapshot();
            let snapshot = Arc::new(candidate.snapshot.clone());
            if workspace
                .page_history
                .restore_without_selection(
                    &mut map.state,
                    &current,
                    &snapshot,
                    *direction,
                    target,
                    candidate.page.watermark,
                )
                .is_ok()
            {
                map.replace_paged_snapshot(Arc::clone(&snapshot));
                workspace.page_history.set_cursor(super::HistoryCursor {
                    after: candidate.effective_request.after,
                    before: candidate.effective_request.before,
                });
                live_state.snapshot = Some(snapshot);
                live_state.revision = Some(candidate.page.watermark);
                let restored_revision = candidate.page.watermark;
                workspace.displayed_page = Some(candidate);
                workspace.page_transition = None;
                workspace.pending_page = None;
                workspace.page_loading = false;
                workspace.file_message = Some("Saved selection was removed".into());
                if workspace
                    .paged_view
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.page.watermark.0 > restored_revision.0)
                    && let Some(feed) = &workspace.paged
                {
                    feed.refresh();
                }
                restored = true;
            }
        }
        match result {
            _ if restored => {}
            Ok(paged_live::SeekResult::Found(request)) => {
                if let Some(feed) = &workspace.paged {
                    feed.navigate(request.clone());
                }
                workspace.pending_page = Some(request);
                workspace.page_loading = true;
            }
            result => {
                workspace.page_transition = None;
                workspace.file_message = Some(match result {
                    Ok(paged_live::SeekResult::Missing) => {
                        "Saved selection was removed; history cannot be restored".into()
                    }
                    Ok(paged_live::SeekResult::Moved) => {
                        "Saved selection moved to another directory".into()
                    }
                    Err(error) => format!("Cannot locate saved selection: {error}"),
                    Ok(paged_live::SeekResult::Found(_)) => unreachable!(),
                });
                if let (Some(feed), Some(current)) = (&workspace.paged, &workspace.displayed_page) {
                    let request = current.effective_request.clone();
                    feed.navigate(request.clone());
                    workspace.pending_page = Some(request);
                    workspace.page_loading = true;
                } else {
                    workspace.pending_page = None;
                    workspace.page_loading = false;
                }
            }
        }
        *dirty = true;
    }
    Ok(())
}

fn page_input_blocked<R: FrameSource>(
    workspace: Option<&Workspace>,
    app: Option<&MapApp<'_, R>>,
    event: &Event,
) -> bool {
    if app.is_some_and(|map| map.context() == Context::Map)
        && matches!(event, Event::Key(key) if key.code == crossterm::event::KeyCode::Char('c') && key.modifiers == crossterm::event::KeyModifiers::CONTROL)
    {
        return false;
    }
    if workspace.is_some_and(|workspace| workspace.gap_barrier.is_some())
        && let Some(map) = app
    {
        if map.help.is_open()
            || matches!(
                event,
                Event::Resize(..) | Event::FocusGained | Event::FocusLost
            )
        {
            return false;
        }
        if map.tree.editor.is_some() {
            return matches!(event, Event::Key(key) if key.code == crossterm::event::KeyCode::Enter)
                || matches!(event, Event::Mouse(_));
        }
        if let Some(review) = &map.tree.review {
            if matches!(review.context(), Context::Editor(_)) {
                return matches!(event, Event::Key(key) if key.code == crossterm::event::KeyCode::Enter)
                    || matches!(event, Event::Mouse(_));
            }
            use crossterm::event::KeyCode;
            return !matches!(event, Event::Key(key)
                if key.modifiers.is_empty()
                    && matches!(key.code, KeyCode::Esc | KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End | KeyCode::Char('j' | 'k' | 'g' | 'G' | '?')));
        }
        if map.overlay.is_some() || map.list.is_some() {
            use crossterm::event::KeyCode;
            return !matches!(event, Event::Key(key)
                if key.modifiers.is_empty()
                    && matches!(key.code, KeyCode::Esc | KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End | KeyCode::Char('j' | 'k' | 'g' | 'G' | '?')));
        }
        if matches!(event, Event::Key(key)
            if matches!(key.code, crossterm::event::KeyCode::F(3) | crossterm::event::KeyCode::BackTab | crossterm::event::KeyCode::Tab)
                && !key.modifiers.intersects(crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT))
        {
            return false;
        }
        if map.panels.focus() == super::panels::Pane::Types
            && map.type_recovery.unresolved_count() > 0
            && matches!(event, Event::Key(key)
                if (key.code == crossterm::event::KeyCode::Char('U')
                    || key.code == crossterm::event::KeyCode::Char('u') && key.modifiers.contains(crossterm::event::KeyModifiers::SHIFT))
                    && !key.modifiers.intersects(crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT))
        {
            return false;
        }
        return !matches!(event, Event::Key(key) if matches!(key.code, crossterm::event::KeyCode::Char('?') | crossterm::event::KeyCode::Char('q')) && key.modifiers.is_empty());
    }
    if workspace.is_some_and(|workspace| {
        workspace.page_loading
            && matches!(
                workspace.page_transition,
                Some(PageTransition::Recover { .. })
            )
    }) && let Event::Key(key) = event
    {
        use crossterm::event::{KeyCode, KeyModifiers};
        let zoom = matches!(key.code, KeyCode::Char('+' | '-' | '='))
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let pan = matches!(
            key.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
        ) && key.modifiers == KeyModifiers::SHIFT;
        if zoom || pan {
            return false;
        }
    }
    workspace.is_some_and(|workspace| workspace.page_loading)
        && app.is_some_and(|map| !map.help.is_open())
        && (matches!(event, Event::Key(key) if !matches!(key.code, crossterm::event::KeyCode::Char('?') | crossterm::event::KeyCode::Char('q')))
            || matches!(event, Event::Mouse(_)))
}

fn poll_source_roots<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    dirty: &mut bool,
) -> Result<(), FrameError> {
    if workspace.paged.is_some()
        && (!workspace.source_roots_requested
            || workspace
                .source_roots_retry_at
                .is_some_and(|at| Instant::now() >= at))
        && workspace.source_roots_job.is_none()
        && let Some(client) = workspace.client.clone()
    {
        workspace.source_roots_requested = true;
        workspace.source_roots_retry_at = None;
        workspace.source_roots_job = Some(Job::start(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    runtime
                        .block_on(client.status())
                        .map(|status| status.roots.into_iter().map(|item| item.root).collect())
                        .map_err(|error| error.to_string())
                })
        })?);
    }
    if let Some(job) = &workspace.source_roots_job
        && let Some(result) = job.poll()?
    {
        workspace.source_roots_job = None;
        if let Ok(mut roots) = result {
            roots.retain(|path| path.is_absolute());
            roots.sort();
            roots.dedup();
            roots.truncate(4096);
            workspace.source_roots = roots;
        } else {
            workspace.source_roots_retry_at = Some(Instant::now() + Duration::from_secs(1));
        }
    }
    if let Some(map) = app
        && workspace.paged.is_some()
        && workspace.source_roots_job.is_none()
    {
        let current = map.snapshot.root().path.clone();
        if !workspace.source_roots.contains(&current) {
            workspace.source_roots.push(current.clone());
        }
        if let Some(index) = workspace
            .source_roots
            .iter()
            .position(|root| *root == current)
        {
            *dirty |= map.set_indexed_roots(index, workspace.source_roots.len());
        }
    }
    Ok(())
}

fn start_fresh_source(
    workspace: &mut Workspace,
    root: PathBuf,
    warning: Option<String>,
) -> Result<(), FrameError> {
    let client = workspace
        .client
        .clone()
        .ok_or("indexed source is unavailable")?;
    let job = Job::start(move || {
        let request = crate::api::DirectoryRequest {
            root,
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
            .and_then(|runtime| {
                runtime
                    .block_on(paged_live::fetch(&client, request))
                    .map_err(|error| error.to_string())
            })
    })?;
    workspace.source_jump = Some(SourceJump::Preparing {
        entry: None,
        warning,
        job,
    });
    workspace.page_loading = true;
    workspace.file_message = Some("Loading indexed source…".into());
    Ok(())
}

fn start_saved_source(
    workspace: &mut Workspace,
    root: PathBuf,
    interval: Duration,
) -> Result<(), FrameError> {
    if let Some(mut saved) = workspace.saved_sources.take(&root) {
        let client = workspace
            .client
            .clone()
            .ok_or("indexed source is unavailable")?;
        let feed = match start_replay_feed(workspace, client, saved.frame.request.clone(), interval)
        {
            Ok(feed) => feed,
            Err(error) => {
                let _ = workspace.saved_sources.save(saved);
                return Err(error.into());
            }
        };
        if saved.offer(&feed).is_ok() {
            workspace.source_jump = Some(SourceJump::Replaying {
                feed,
                saved: Box::new(saved),
                fallback: Some(root),
                warning: None,
            });
            workspace.page_loading = true;
            workspace.file_message = Some("Verifying saved source history…".into());
            return Ok(());
        }
        let _ = workspace.saved_sources.save(saved);
        workspace.unresolved_sources.insert(root.clone());
    }
    let warning = workspace
        .unresolved_sources
        .remove(&root)
        .then(|| "Saved source history unavailable; opened a fresh view".into());
    start_fresh_source(workspace, root, warning)
}

/// Replaying a source must not start a scan, but a live view should keep
/// following provisional scans started by the service or other clients.
fn start_replay_feed(
    workspace: &Workspace,
    client: Client,
    request: crate::api::DirectoryRequest,
    interval: Duration,
) -> io::Result<PagedFeed> {
    if workspace
        .paged
        .as_ref()
        .is_some_and(PagedFeed::follows_previews)
    {
        PagedFeed::start_observing(client, request, None, interval)
    } else {
        PagedFeed::start_read_only(client, request, None, interval)
    }
}

fn cancel_source_jump(workspace: &mut Workspace) {
    if let Some(SourceJump::Replaying {
        saved,
        fallback: Some(_),
        ..
    }) = workspace.source_jump.take()
    {
        let _ = workspace.saved_sources.save(*saved);
    } else {
        workspace.source_jump = None;
    }
}

fn source_return_unavailable(
    workspace: &mut Workspace,
    fallback: &Option<PathBuf>,
    message: &str,
) -> Result<(), FrameError> {
    if let Some(root) = fallback {
        workspace.unresolved_sources.insert(root.clone());
        start_fresh_source(
            workspace,
            root.clone(),
            Some("Saved source history was unavailable; opened a fresh view".into()),
        )?;
    } else {
        workspace.page_loading = false;
        workspace.file_message = Some(message.into());
    }
    Ok(())
}

/// Keep the current frame visible while the target source replays its pinned
/// search evidence. The target worker is never installed before that fence.
fn poll_source_jump<R: FrameSource>(
    workspace: &mut Workspace,
    app: &mut Option<MapApp<'_, R>>,
    live: &mut LiveView,
    interval: Duration,
    dirty: &mut bool,
) -> Result<(), FrameError> {
    let prepared = match workspace.source_jump.as_ref() {
        Some(SourceJump::Preparing { job, .. }) => job.poll()?,
        _ => None,
    };
    if let Some(result) = prepared {
        let Some(SourceJump::Preparing { entry, warning, .. }) = workspace.source_jump.take()
        else {
            unreachable!()
        };
        match result {
            Ok(frame) => {
                if workspace.degraded_source.is_some() {
                    let root = frame.snapshot.root().path.clone();
                    let client = workspace
                        .client
                        .clone()
                        .ok_or("indexed source is unavailable")?;
                    let feed =
                        PagedFeed::start_read_only(client, frame.request.clone(), None, interval)?;
                    if let Some(old) = workspace.paged.replace(feed) {
                        workspace.retired_paged =
                            Some(RetiredPaged(Some(std::thread::spawn(move || drop(old)))));
                    }
                    workspace.degraded_source = Some(root);
                    workspace.paged_view = PagedView::default();
                    workspace.gap_barrier = None;
                    begin_untrusted_reset(
                        workspace,
                        app,
                        live,
                        (frame.page.watermark, u64::MAX - 2),
                        dirty,
                    );
                    return Ok(());
                }
                let frame = Arc::new(frame);
                let mut state = super::MapState::new(&frame.snapshot);
                if let Some(entry) = entry {
                    state.jump(&frame.snapshot, entry.id);
                }
                let mut saved = saved_sources::SavedSource::capture(
                    frame.clone(),
                    state,
                    super::PagedHistory::default(),
                    frame.page.watermark,
                    Vec::new(),
                    0,
                    false,
                );
                let client = workspace
                    .client
                    .clone()
                    .ok_or("indexed source is unavailable")?;
                let feed = start_replay_feed(workspace, client, frame.request.clone(), interval)?;
                if saved.offer(&feed).is_err() {
                    workspace.page_loading = false;
                    workspace.file_message =
                        Some("Search result identity is unresolved; search again".into());
                } else {
                    workspace.source_jump = Some(SourceJump::Replaying {
                        feed,
                        saved: Box::new(saved),
                        fallback: None,
                        warning,
                    });
                    workspace.file_message = Some("Verifying search result history…".into());
                }
            }
            Err(_) => {
                workspace.page_loading = false;
                workspace.file_message = Some("Search result changed; search again".into());
            }
        }
        *dirty = true;
    }
    let outcome = match workspace.source_jump.as_mut() {
        Some(SourceJump::Replaying { feed, saved, .. }) => {
            feed.poll_stage();
            if feed.view.has_changed().map_err(io::Error::other)? {
                let view = feed.view.borrow_and_update().clone();
                let ready = saved.observe(feed, &view);
                if !view.identity_changes.is_empty() {
                    Some(Err(()))
                } else if ready {
                    Some(Ok(view))
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(outcome) = outcome else {
        return Ok(());
    };
    let Some(SourceJump::Replaying {
        feed,
        mut saved,
        fallback,
        warning,
    }) = workspace.source_jump.take()
    else {
        unreachable!()
    };
    let Ok(view) = outcome else {
        if let Some(root) = fallback {
            workspace.unresolved_sources.insert(root.clone());
            start_fresh_source(
                workspace,
                root,
                Some("Saved source changed; opened a fresh view".into()),
            )?;
            *dirty = true;
            return Ok(());
        }
        source_return_unavailable(
            workspace,
            &fallback,
            "Search result changed during replay; search again",
        )?;
        *dirty = true;
        return Ok(());
    };
    let Some(frame) = view.frame.clone() else {
        return Ok(());
    };
    if frame.page.watermark != saved.frame.page.watermark {
        let evidence = view
            .interest_evidence
            .as_ref()
            .filter(|(at, _)| *at == frame.page.watermark);
        let Some((revision, entries)) = evidence else {
            source_return_unavailable(
                workspace,
                &fallback,
                "Source history could not be verified; search again",
            )?;
            *dirty = true;
            return Ok(());
        };
        if saved.history.advance_interests(
            saved.frame.page.watermark,
            *revision,
            entries,
            &view.identity_changes,
        ) > 0
        {
            source_return_unavailable(
                workspace,
                &fallback,
                "Source history changed; search again",
            )?;
            *dirty = true;
            return Ok(());
        }
    }
    let decision = super::paged_refresh::PagedRefresh::capture(
        &saved.state,
        &saved.frame.snapshot,
        frame.page.watermark,
    )
    .map(|plan| {
        plan.decide(
            &frame.snapshot,
            frame.page.watermark,
            super::paged_refresh::SelectionEvidence::Unchecked,
        )
    });
    if !matches!(decision, Some(super::paged_refresh::RefreshDecision::Apply)) {
        source_return_unavailable(
            workspace,
            &fallback,
            "Search result is not visible at the current revision; search again",
        )?;
        *dirty = true;
        return Ok(());
    }
    let Some(map) = app.as_mut() else {
        workspace.page_loading = false;
        workspace.file_message = Some("The previous map is unavailable; search again".into());
        *dirty = true;
        return Ok(());
    };
    let proven = match saved.proven_entries(&view) {
        Ok(entries) => entries,
        Err(_) => {
            workspace.page_loading = false;
            workspace.file_message = Some("Source identity proof is incomplete; try again".into());
            *dirty = true;
            return Ok(());
        }
    };
    // View/history interests can include a quarantined marked path. They do
    // not prove that the mark itself was part of the replayed baseline.
    let proven_marks: HashSet<PathBuf> = if fallback.is_some() && !workspace.quarantine_all_marks {
        workspace
            .selection
            .filesystem()
            .iter()
            .filter(|mark| mark.source_root() == saved.frame.snapshot.root().path)
            .filter(|mark| !workspace.quarantined_marks.contains(mark.path()))
            .filter(|mark| {
                workspace
                    .mark_evidence
                    .get(mark.path())
                    .is_some_and(|(revision, old)| {
                        *revision == saved.frame.page.watermark
                            && mark.matches_in(&saved.frame.snapshot, old)
                            && proven.iter().any(|entry| {
                                entry.id == old.id && mark.matches_in(&frame.snapshot, entry)
                            })
                    })
            })
            .map(|mark| mark.path().to_path_buf())
            .collect()
    } else {
        HashSet::new()
    };
    if let Some(previous) = workspace.displayed_page.clone() {
        let root = &previous.snapshot.root().path;
        let marked: Vec<_> = workspace
            .selection
            .filesystem()
            .iter()
            .filter(|mark| mark.source_root() == root)
            .collect();
        let extras: Vec<_> = marked
            .iter()
            .filter_map(|mark| {
                workspace
                    .mark_evidence
                    .get(mark.path())
                    .filter(|(revision, _)| *revision == previous.page.watermark)
                    .map(|(_, entry)| entry.clone())
            })
            .collect();
        let unresolved = marked.len().saturating_sub(extras.len());
        let history = std::mem::take(&mut workspace.page_history);
        let old = saved_sources::SavedSource::capture(
            previous.clone(),
            map.state.clone(),
            history,
            map.revision.unwrap_or(Revision(u64::MAX)),
            extras,
            unresolved,
            true,
        );
        if let Some(evicted) = workspace.saved_sources.save(old) {
            workspace.unresolved_sources.insert(evicted);
        }
    } else {
        workspace.page_history = super::PagedHistory::default();
    }
    let (state, history) = (*saved).into_state();
    let snapshot = Arc::new(frame.snapshot.clone());
    let _ = map.switch_root(snapshot.clone(), None);
    map.restore_pending_state(state);
    map.remote_tree = None;
    workspace.tree_rebuild_after = None;
    map.invalidate_types_history();
    map.revision = Some(frame.page.watermark);
    workspace.page_history = history;
    workspace.history_changes.clear();
    workspace.paged = Some(feed);
    workspace.paged_view = view;
    workspace.displayed_page = Some(frame.clone());
    workspace.pending_page = None;
    workspace.page_transition = None;
    workspace.search_seek = None;
    workspace.search_source = None;
    workspace.search_revision = None;
    if !workspace.starts_in_search
        && let Some(search) = &mut workspace.search
    {
        search.suspend_index();
    }
    workspace.tree_requests.clear();
    workspace.tree_page = None;
    if let Some(search) = workspace.tree_search.take() {
        search.cancel.store(true, Ordering::Relaxed);
    }
    workspace.type_worker = None;
    workspace.type_pending = None;
    workspace.type_cursors = None;
    workspace.type_failed = None;
    workspace.type_retry = None;
    workspace.remote_candidates = None;
    workspace.candidates = None;
    workspace.candidates_open = false;
    workspace.summary_job = None;
    workspace.summary_failed = None;
    workspace.summary_retry_at = None;
    workspace.selection_generation = workspace.selection_generation.wrapping_add(1);
    workspace.refresh_probe = None;
    workspace.refresh_page = None;
    workspace.refresh_blocked = None;
    workspace.invalidated_page_ids.clear();
    for mark in workspace
        .selection
        .filesystem()
        .iter()
        .filter(|mark| mark.source_root() == snapshot.root().path)
    {
        workspace.mark_evidence.remove(mark.path());
        workspace.quarantined_marks.remove(mark.path());
    }
    workspace.quarantine_all_marks =
        workspace.selection.filesystem().len() > super::paged_projection::MAX_TRACKED;
    if !workspace.quarantine_all_marks {
        for mark in workspace
            .selection
            .filesystem()
            .iter()
            .filter(|mark| mark.source_root() == snapshot.root().path)
        {
            if let Some(entry) = proven_marks
                .contains(mark.path())
                .then_some(())
                .and_then(|_| {
                    proven
                        .iter()
                        .find(|entry| mark.matches_in(&snapshot, entry))
                })
            {
                workspace.mark_evidence.insert(
                    mark.path().to_path_buf(),
                    (frame.page.watermark, entry.clone()),
                );
            } else {
                workspace
                    .quarantined_marks
                    .insert(mark.path().to_path_buf());
            }
        }
    }
    workspace.flags_changed = true;
    workspace.page_loading = false;
    workspace.file_message = warning;
    live.snapshot = Some(snapshot);
    live.revision = Some(frame.page.watermark);
    *dirty = true;
    Ok(())
}

fn retry_blocked_refresh<R: FrameSource>(workspace: &mut Workspace, map: &MapApp<'_, R>) {
    if workspace
        .refresh_blocked
        .as_ref()
        .is_some_and(|plan| !plan.still_matches(&map.state, &map.snapshot))
    {
        workspace.refresh_blocked = None;
        if let Some(feed) = &workspace.paged {
            feed.refresh();
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The session and single reader are shared by every route"
)]
fn event_loop_inner<R: FrameSource, B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    session: &mut Session,
    reader: &mut Option<MapInput>,
    mut app: Option<MapApp<'_, R>>,
    mut options: Options,
    mut configuration: Option<(Config, Scope, TerminalPalette)>,
    workspace: Option<(Workspace, Option<R>, TerminalPalette)>,
    mut vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError>
where
    B::Error: std::error::Error + Send + Sync + 'static + From<io::Error>,
{
    let interval = frame_interval(fps).max(Duration::from_millis(50));
    let (mut workspace, mut live_renderer, mut palette) = match workspace {
        Some((workspace, renderer, palette)) => (Some(workspace), renderer, Some(palette)),
        None => (None, None, None),
    };
    let mut live_state = LiveView::default();
    // The preview has its own renderer and state: its IDs must never become
    // the committed map's navigation or cleanup evidence.
    let mut paged_preview_app: Option<MapApp<'static, TerminalMapSource>> = None;
    let mut paged_preview_palette = None::<TerminalPalette>;
    let mut local_scan_state: Option<LocalScanView> = workspace
        .as_ref()
        .and_then(|workspace| workspace.local_scan.as_ref())
        .map(|feed| feed.view.borrow().clone());
    let mut next_scan_animation = Instant::now();
    let mut scan_frame = 0usize;
    let mut local_snapshot_applied: Option<Arc<Snapshot>> = None;
    let mut waiting_input = Input::new(vim);
    waiting_input.set_config_available(configuration.is_some());
    let mut waiting_help = ShortcutHelp::default();
    let size = terminal.size()?;
    let mut area = Rect::new(0, 0, size.width, size.height);
    let mut body = area;
    let mut aspect = cell_aspect(area.width, area.height);
    let mut dirty = true;
    let mut requested = true;
    let mut redraw_gate = TimedGate::new(interval, Instant::now());
    let mut config_view = None::<ConfigView>;
    let mut config_open = false;
    let mut previous_pane = None;
    let mut previous_title = String::new();
    #[cfg(test)]
    let mut previous_observation = None::<LoopObservation>;
    #[cfg(test)]
    let mut processed_inputs = 0_u64;
    #[cfg(test)]
    let mut next_observation = Instant::now();
    metrics::viewport(area.width, area.height);
    loop {
        #[cfg(test)]
        if let Some(pause) = workspace
            .as_mut()
            .and_then(|workspace| workspace.multi_ui_pause.as_mut())
            && pause.requested.swap(false, Ordering::AcqRel)
        {
            let _ = pause.entered.send(());
            pause
                .resume
                .recv_timeout(Duration::from_secs(20))
                .map_err(io::Error::other)?;
        }
        requested |= dirty;
        let pane = surface(app.as_ref(), workspace.as_ref(), config_open);
        if let (Some(map), Some(feed)) = (
            app.as_ref(),
            workspace
                .as_ref()
                .and_then(|workspace| workspace.local_scan.as_ref()),
        ) {
            let directory = map.state.browse_root();
            feed.browse_remote_directory(
                (directory != map.snapshot.root().id).then_some(directory),
            );
        }
        if let Some(workspace) = workspace.as_mut() {
            let mut closed = false;
            let mut paged_ready = None;
            if let Some(feed) = workspace.local_scan.as_mut() {
                let (latest, is_closed) = feed.poll();
                if let Some(latest) = latest {
                    if latest.problem.is_some()
                        && latest
                            .snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.root().stale)
                    {
                        invalidate_stale_local_authority(workspace);
                        if let Some(review) = app.as_mut().and_then(|map| map.tree.review.as_mut())
                        {
                            review.invalidate_scope();
                        }
                    }
                    // A new scan generation must not leave the old paged
                    // preview visible while its replacement is opening.
                    if latest.active
                        && latest.paged_ready.is_none()
                        && workspace.local_preview.is_some()
                        && let Some(snapshot) = &latest.snapshot
                    {
                        let old_feed = workspace.paged.take();
                        let old_index = workspace.local_index.take();
                        let old_preview = workspace.local_preview.take();
                        let previous = workspace.retired_paged.take();
                        workspace.retired_paged =
                            Some(RetiredPaged(Some(std::thread::spawn(move || {
                                drop(old_feed);
                                drop(old_index);
                                drop(old_preview);
                                drop(previous);
                            }))));
                        workspace.client.take();
                        workspace.displayed_page = None;
                        workspace.paged_view = PagedView::default();
                        workspace.page_history = super::PagedHistory::default();
                        workspace.pending_page = None;
                        workspace.page_loading = false;
                        workspace.initial_local_directory = None;
                        workspace.local_scan_authority = None;
                        workspace.local_file_root = None;
                        workspace.trusted_cleanup_roots.clear();
                        if workspace.pending_review.take().is_some() {
                            workspace.popup = None;
                        }
                        workspace.page_transition = None;
                        workspace.page_seek = None;
                        workspace.refresh_probe = None;
                        workspace.refresh_page = None;
                        workspace.refresh_blocked = None;
                        workspace.search_seek = None;
                        cancel_source_jump(workspace);
                        workspace.tree_requests.clear();
                        workspace.tree_page = None;
                        workspace.tree_rebuild_after = None;
                        if let Some(search) = workspace.tree_search.take() {
                            search.cancel.store(true, Ordering::Relaxed);
                        }
                        workspace.gap_barrier = None;
                        workspace.source_roots.clear();
                        workspace.source_roots_job = None;
                        workspace.source_roots_requested = false;
                        workspace.history_changes.clear();
                        workspace.invalidated_page_ids.clear();
                        workspace.invalidated_group_selection = None;
                        workspace.mark_evidence.clear();
                        workspace.type_marks.quarantine_all()?;
                        workspace.type_worker = None;
                        workspace.type_pending = None;
                        workspace.type_cursors = None;
                        workspace.type_failed = None;
                        workspace.type_retry = None;
                        if let Some(search) = &mut workspace.search {
                            search.suspend_index();
                        }
                        workspace.search_source = None;
                        workspace.search_revision = None;
                        live_state = LiveView::default();
                        if let Some(map) = &mut app {
                            let marks = map.tree.take_selection();
                            for mark in marks.filesystem() {
                                workspace.selection.flag_filesystem(mark.clone());
                            }
                            for object in marks.docker() {
                                workspace.selection.flag_docker(object.clone());
                            }
                            if let Some(review) = &mut map.tree.review {
                                review.invalidate_scope();
                            }
                            map.state = super::MapState::new(snapshot);
                            map.replace_snapshot(Arc::clone(snapshot));
                            map.revision = None;
                            map.input.set_workspace_available(false, false);
                            map.invalidate_types_history();
                            map.remote_tree = None;
                        }
                        workspace.quarantine_all_marks =
                            !workspace.selection.filesystem().is_empty();
                        workspace.selection_generation =
                            workspace.selection_generation.wrapping_add(1);
                        workspace.flags_changed = true;
                        local_snapshot_applied = Some(snapshot.clone());
                    }
                    workspace.local_fallback_reason = latest.fallback_reason;
                    workspace.local_provider = latest.provider;
                    if workspace.local_preview.is_none()
                        && workspace.local_scan_authority.is_none()
                        && let Some(authority) = &latest.authority
                    {
                        workspace.local_scan_authority = Some(authority.clone());
                    }
                    if !latest.active
                        && workspace.file_message.as_deref() == Some("Loading provisional page...")
                    {
                        workspace.file_message = None;
                    }
                    if !latest.active
                        && !latest.following
                        && let Some(problem) = &latest.problem
                        && latest
                            .paged_ready
                            .as_ref()
                            .is_none_or(|ready| ready.preview.is_none())
                    {
                        return Err(io::Error::other(problem.clone()).into());
                    }
                    if !latest.active
                        && latest.problem.is_none()
                        && latest.snapshot.is_some()
                        && latest.paged_ready.is_none()
                        && workspace.local_after_scan
                    {
                        workspace.local_after_scan = false;
                        workspace.local = true;
                        if let Some(map) = app.as_mut() {
                            map.input.set_workspace_available(true, false);
                        }
                    }
                    paged_ready = latest.paged_ready.clone();
                    local_scan_state = Some(latest);
                    dirty = true;
                }
                closed = is_closed;
            }
            if closed {
                workspace.local_scan.take();
            }
            if let (Some(feed), Some(map)) = (workspace.local_scan.as_ref(), app.as_mut())
                && feed.is_remote_refresh()
                && workspace.paged.is_none()
            {
                map.input.set_pages_available(feed.has_remote_pages());
                if feed.has_remote_page()
                    && workspace.file_message.as_deref() == Some("Loading provisional page...")
                {
                    workspace.file_message = None;
                }
            }
            // Keep at most one retirement chain alive. If the new generation
            // is ready first, retry its installation after the old worker exits.
            if workspace.local_preview.is_none() && paged_ready.is_none() {
                paged_ready = local_scan_state
                    .as_ref()
                    .and_then(|state| state.paged_ready.clone());
            }
            if workspace.retired_paged.as_ref().is_some_and(|worker| {
                worker
                    .0
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished())
            }) {
                paged_ready = None;
            } else {
                drop(workspace.retired_paged.take());
            }
            if let Some(ready) = paged_ready
                && ready.preview.as_ref().is_none_or(|preview| {
                    workspace
                        .local_preview
                        .as_ref()
                        .is_none_or(|current| !Arc::ptr_eq(current, preview))
                })
            {
                let owner = ready
                    .preview
                    .clone()
                    .map(|owner| owner as Arc<dyn Send + Sync>)
                    .or_else(|| ready.database_owner.clone());
                let existing = ready.opened.is_some();
                let (mut local, mut initial, file_root, cleanup_roots) = if let Some(opened) =
                    &ready.opened
                {
                    let opened = opened
                        .lock()
                        .map_err(|_| io::Error::other("local index handoff failed"))?
                        .take()
                        .ok_or_else(|| {
                            io::Error::other("local index handoff was already consumed")
                        })?;
                    (
                        opened.local,
                        opened.initial,
                        opened.file_root,
                        opened.cleanup_roots,
                    )
                } else {
                    let local = crate::api::LocalIndex::open_with_owner(&ready.database, owner)?;
                    let initial = local.resolve_directory(&ready.root)?;
                    (local, initial, None, Vec::new())
                };
                if initial.revision < ready.revision
                    || (ready.preview.is_none() && initial.revision != ready.revision)
                {
                    return Err(
                        "local index changed while opening the refreshed scan; retry".into(),
                    );
                }
                let requested_local_authority =
                    ready.preview.is_none() && workspace.local_after_scan;
                let authority = if requested_local_authority {
                    workspace
                        .local_scan_authority
                        .take()
                        .filter(|authority| authority.root.matches_indexed(&initial.source))
                } else {
                    None
                };
                if let Some(authority) = &authority {
                    drop(local);
                    local = crate::api::LocalIndex::open_refreshable(
                        &ready.database,
                        initial.source.clone(),
                        &authority.root,
                        authority.ntfs_mft,
                        ready.database_owner.clone(),
                    )?;
                    initial = local.resolve_directory(&ready.root)?;
                    if initial.revision != ready.revision
                        || !authority.root.matches_indexed(&initial.source)
                    {
                        return Err("local index changed while enabling cleanup; retry".into());
                    }
                }
                initial.require_exact_revision = ready.preview.is_none() && !existing;
                let client = local.client();
                let request = crate::api::DirectoryRequest {
                    root: initial.source.path.clone(),
                    directory: Some(initial.directory.id),
                    after: None,
                    before: None,
                    limit: 256,
                    watermark: None,
                };
                let paged = PagedFeed::start_read_only(
                    client.clone(),
                    request.clone(),
                    Some(initial.source.path.clone()),
                    interval,
                )?;
                if ready.preview.is_none() {
                    workspace.local_scan.take();
                    workspace.local_after_scan = false;
                }
                workspace.local = false;
                workspace.local_file_root = file_root;
                workspace.trusted_cleanup_roots = cleanup_roots;
                if requested_local_authority && authority.is_none() {
                    workspace.file_message = Some("The scan root could not be verified; local cleanup and file actions are unavailable".into());
                }
                if let Some(authority) = authority {
                    workspace.local_file_root = Some(initial.source.path.clone());
                    workspace.trusted_cleanup_roots.push(authority.root);
                }
                if workspace.pending_review.take().is_some() {
                    workspace.popup = None;
                }
                if let Some(map) = &mut app {
                    let preview_marks = map.tree.take_selection();
                    for mark in preview_marks.filesystem() {
                        workspace.selection.flag_filesystem(mark.clone());
                    }
                    for object in preview_marks.docker() {
                        workspace.selection.flag_docker(object.clone());
                    }
                    if let Some(review) = &mut map.tree.review {
                        review.invalidate_scope();
                    }
                    map.invalidate_types_history();
                    map.remote_tree = None;
                }
                workspace.type_marks.quarantine_all()?;
                workspace.page_transition = None;
                workspace.page_seek = None;
                workspace.refresh_probe = None;
                workspace.refresh_page = None;
                workspace.refresh_blocked = None;
                workspace.search_seek = None;
                cancel_source_jump(workspace);
                if let Some(search) = &mut workspace.search {
                    search.suspend_index();
                }
                workspace.search_source = None;
                workspace.search_revision = None;
                workspace.tree_requests.clear();
                workspace.tree_page = None;
                workspace.tree_rebuild_after = None;
                if let Some(search) = workspace.tree_search.take() {
                    search.cancel.store(true, Ordering::Relaxed);
                }
                if let Some(capture) = workspace.indexed_capture.take()
                    && let Some(worker) = &mut workspace.type_worker
                {
                    worker.cancel_indexed_capture(capture.generation);
                }
                if let Some(capture) = workspace.multi_capture.take()
                    && let Some(generation) = capture.types_generation
                    && let Some(worker) = &mut workspace.type_worker
                {
                    worker.cancel_indexed_capture(generation);
                }
                workspace.type_worker = None;
                workspace.type_pending = None;
                workspace.type_cursors = None;
                workspace.type_failed = None;
                workspace.type_retry = None;
                workspace.remote_candidates = None;
                workspace.candidates = None;
                workspace.candidates_open = false;
                if let Some(modal) = &mut workspace.indexed_review {
                    modal.host.invalidate_scope(&mut modal.input);
                }
                workspace.summary_job = None;
                workspace.saved_sources = saved_sources::SavedSources::default();
                workspace.history_changes.clear();
                workspace.invalidated_page_ids.clear();
                workspace.invalidated_group_selection = None;
                workspace.gap_barrier = None;
                workspace.degraded_source = None;
                workspace.degraded_generation = None;
                workspace.source_roots.clear();
                workspace.source_roots_job = None;
                workspace.source_roots_requested = false;
                live_state = LiveView::default();
                workspace.mark_evidence.clear();
                workspace.quarantined_marks.clear();
                workspace.quarantine_all_marks = !workspace.selection.filesystem().is_empty();
                workspace.selection_generation = workspace.selection_generation.wrapping_add(1);
                workspace.flags_changed = true;
                workspace.paged.take();
                workspace.displayed_page = None;
                workspace.paged_view = PagedView::default();
                workspace.page_history = super::PagedHistory::default();
                workspace.client = Some(client);
                workspace.local_index = Some(local);
                workspace.local_preview = ready.preview.clone();
                workspace.initial_local_directory = Some(initial);
                workspace.page_loading = true;
                workspace.pending_page = Some(request);
                workspace.paged = Some(paged);
                if ready.preview.is_none() {
                    local_scan_state = None;
                }
                dirty = true;
            }
            if local_scan_state.as_ref().is_some_and(|state| {
                !state.active && state.problem.is_none() && state.snapshot.is_some()
            }) && let Some(follow) = local_scan_state
                .as_ref()
                .and_then(|state| state.remote_follow.clone())
                && (workspace.force_follow_root.is_some() || follow.client.is_some())
                && let Some(client) = follow.client.clone().or_else(|| workspace.client.clone())
            {
                workspace.force_follow_root.take();
                if let Some(state) = &mut local_scan_state {
                    state.remote_follow = None;
                }
                workspace.client = Some(client.clone());
                if let Some(probe) = follow.refresh_probe {
                    if matches!(probe, RemoteRefreshProbe::Direct)
                        && (workspace.local_file_root.is_some()
                            || !workspace.trusted_cleanup_roots.is_empty())
                    {
                        return Err(
                            "direct MFT views do not grant local file actions or cleanup authority"
                                .into(),
                        );
                    }
                    let feed = match probe {
                        RemoteRefreshProbe::Direct => {
                            workspace.file_message = Some("Direct MFT data is provisional; notifications can be delayed or missed".into());
                            LocalScanFeed::start_direct_refresh(client, follow.root.clone())?
                        }
                        RemoteRefreshProbe::Forced => {
                            LocalScanFeed::start_remote_refresh(client, follow.root.clone())?
                        }
                        RemoteRefreshProbe::Initial => {
                            LocalScanFeed::start_remote_initial(client, follow.root.clone())?
                        }
                    };
                    local_scan_state = Some(feed.view.borrow().clone());
                    workspace.local_scan = Some(feed);
                    workspace.force_follow_root = Some(follow.root);
                    dirty = true;
                } else if let Some(live) = follow.direct {
                    if workspace.local_file_root.is_some()
                        || !workspace.trusted_cleanup_roots.is_empty()
                    {
                        return Err(
                            "direct MFT views do not grant local file actions or cleanup authority"
                                .into(),
                        );
                    }
                    let feed = LocalScanFeed::start_direct(client, follow.root, live)?;
                    local_scan_state = Some(feed.view.borrow().clone());
                    workspace.local_scan = Some(feed);
                    workspace.client = None;
                    workspace.file_message = Some(
                        "Direct MFT data is provisional; notifications can be delayed or missed"
                            .into(),
                    );
                    dirty = true;
                } else {
                    let request = crate::api::DirectoryRequest {
                        root: follow.root.clone(),
                        directory: follow.directory,
                        after: None,
                        before: None,
                        limit: 256,
                        watermark: None,
                    };
                    let revision = follow.revision;
                    workspace.initial_local_directory = follow.initial.clone();
                    if let Some(canonical) = &follow.live_canonical {
                        workspace.feed = Some(LiveFeed::start_initial(
                            client.clone(),
                            follow.root.clone(),
                            canonical.clone(),
                            interval,
                        )?);
                    }
                    if workspace.file_message.as_deref()
                        == Some(
                            "Direct MFT data is provisional; notifications can be delayed or missed",
                        )
                    {
                        workspace.file_message = None;
                    }
                    let waiting_for_pinned_page = revision.is_some();
                    let request_live = follow.live_canonical.is_some();
                    let canonical = follow.live_canonical.unwrap_or(follow.root);
                    workspace.paged = Some(if let Some(revision) = revision {
                        PagedFeed::start_read_only_pinned(
                            client,
                            request,
                            Some(canonical),
                            interval,
                            revision,
                        )?
                    } else if request_live {
                        PagedFeed::start_live(client, request, Some(canonical), interval)?
                    } else {
                        PagedFeed::start_read_only(client, request, Some(canonical), interval)?
                    });
                    workspace.initial_preview_feed = true;
                    if !waiting_for_pinned_page && let Some(map) = app.as_mut() {
                        map.input.set_workspace_available(true, true);
                    }
                }
            }
        }
        let remote_loading = live_state.progress.as_ref().is_some_and(|progress| {
            progress.loading.is_some()
                && matches!(
                    progress.phase,
                    crate::api::RefreshPhase::Queued
                        | crate::api::RefreshPhase::Scanning
                        | crate::api::RefreshPhase::Committing
                )
        });
        if (local_scan_state.as_ref().is_some_and(|state| state.active) || remote_loading)
            && Instant::now() >= next_scan_animation
        {
            dirty = true;
            scan_frame = scan_frame.wrapping_add(1);
            next_scan_animation = Instant::now() + Duration::from_millis(100);
        }
        if let Some(map) = &mut app {
            dirty |= map.poll_tree_cleanup();
        }
        if let Some(feed) = workspace
            .as_mut()
            .and_then(|workspace| workspace.feed.as_mut())
            && feed.view.has_changed().map_err(io::Error::other)?
        {
            live_state = feed.view.borrow_and_update().clone();
            metrics::invalidate(&mut dirty, pane);
        }
        if live_state.snapshot_limit
            && let Some(workspace) = &mut workspace
            && workspace.paged.is_none()
            && let (Some(client), Some(map)) = (workspace.client.clone(), app.as_ref())
        {
            let root = map.snapshot.root().path.clone();
            let request = crate::api::DirectoryRequest {
                root: root.clone(),
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            };
            let paged = PagedFeed::start_read_only(client, request.clone(), Some(root), interval)?;
            install_snapshot_limit_fallback(
                workspace,
                &mut app,
                &mut live_state,
                paged,
                &mut dirty,
            );
            metrics::invalidate(&mut dirty, pane);
        }
        if let Some(workspace) = &mut workspace {
            poll_source_jump(workspace, &mut app, &mut live_state, interval, &mut dirty)?;
            poll_source_roots(workspace, &mut app, &mut dirty)?;
        }
        if let Some(workspace) = &mut workspace
            && update_degraded_epoch(workspace, &mut app, &mut live_state, &mut dirty)?
        {
            continue;
        }
        // Input in the preceding turn may have changed a cursor or mark.
        // Fence that displayed identity before considering a newer frame.
        if let (Some(workspace), Some(map)) = (&mut workspace, &app) {
            sync_paged_interests(workspace, map);
        }
        if let Some(workspace) = &mut workspace
            && let Some(feed) = &mut workspace.paged
            && feed.view.has_changed().map_err(io::Error::other)?
        {
            let mut next = feed.view.borrow_and_update().clone();
            if workspace.initial_local_directory.is_some()
                && next.frame.is_none()
                && let Some(problem) = &next.problem
            {
                return Err(format!(
                    "the requested local indexed directory changed or is unavailable: {problem}"
                )
                .into());
            }
            if workspace.displayed_page.is_some() && !feed.interest_ready(&next) {
                // Sticky transitions still reach the host, but the page that
                // would replace the user's displayed identity waits until its
                // generation has been replayed to the stream watermark.
                next.frame = workspace.paged_view.frame.clone();
            }
            if workspace.initial_preview_feed && next.frame.is_none() {
                // The committed page is not available yet; keep the live
                // provisional view instead of replacing its status with a page retry.
                workspace.paged_view = next;
            } else {
                if let (Some(initial), Some(frame)) =
                    (&workspace.initial_local_directory, &next.frame)
                    && !local_initial_page_matches(initial, frame)
                {
                    return Err(
                        "the requested local indexed directory changed during startup; retry"
                            .into(),
                    );
                }
                if let (Some(initial), Some(frame), Some(map)) =
                    (&workspace.initial_local_directory, &next.frame, &mut app)
                {
                    let snapshot = Arc::new(frame.snapshot.clone());
                    map.state = super::MapState::new(&snapshot);
                    map.replace_paged_snapshot(Arc::clone(&snapshot));
                    if initial.directory.id != map.state.root()
                        && !map.state.promote(&snapshot, initial.directory.id)
                    {
                        return Err("the requested indexed directory is unavailable".into());
                    }
                    map.revision = Some(frame.page.watermark);
                    map.input.set_workspace_available(true, true);
                    workspace.initial_local_directory = None;
                    if let Some(preview) = &workspace.local_preview {
                        preview.acknowledge();
                    }
                }
                let pinned_page_ready = workspace.initial_preview_feed
                    && next.frame.is_some()
                    && local_scan_state
                        .as_ref()
                        .is_some_and(|state| state.remote_revision.is_some());
                finish_initial_preview(workspace, &mut app, &mut live_state, &next);
                if pinned_page_ready && let Some(map) = app.as_mut() {
                    map.input.set_workspace_available(true, true);
                }
                if accept_paged_view(workspace, &mut app, &mut live_state, next, pane, &mut dirty)?
                {
                    continue;
                }
            }
        }
        if let Some(workspace) = &mut workspace
            && update_degraded_epoch(workspace, &mut app, &mut live_state, &mut dirty)?
        {
            continue;
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &app) {
            sync_paged_interests(workspace, map);
            if let Some(feed) = &mut workspace.paged {
                feed.poll_stage();
            }
        }
        #[cfg(test)]
        if let Some(workspace) = &workspace
            && let Some(observer) = &workspace.observer
        {
            let observation = LoopObservation {
                local_enabled: workspace.local,
                local_preview: workspace.local_preview.is_some(),
                local_scan_problem: local_scan_state.as_ref().and_then(|state| state.problem.clone()),
                processed_inputs,
                source_root_count: workspace.source_roots.len(),
                retired_paged_busy: workspace.retired_paged.as_ref().is_some_and(|worker| {
                    worker.0.as_ref().is_some_and(|thread| !thread.is_finished())
                }),
                unresolved_types_open: workspace.unresolved_types.is_some(),
                unresolved_types_help_open: workspace.unresolved_types.as_ref().is_some_and(|view| view.help.is_open()),
                unresolved_types_selected: workspace.unresolved_types.as_ref().map(|view| view.selected),
                unresolved_types_displayed: workspace.unresolved_types.as_ref().is_some_and(|view| view.displayed.is_some()),
                revision: app.as_ref().and_then(|map| map.revision),
                observed: workspace.paged_view.observed,
                directory: app
                    .as_ref()
                    .and_then(|map| map.snapshot.entry(map.state.root()))
                    .map(|entry| entry.path.clone()),
                browse_root: app
                    .as_ref()
                    .and_then(|map| map.snapshot.entry(map.state.browse_root()))
                    .map(|entry| entry.path.clone()),
                active: app
                    .as_ref()
                    .and_then(MapApp::active_entry)
                    .map(|entry| entry.path.clone()),
                selected_tile: format!("{:?}", app.as_ref().and_then(|map| map.state.selection())),
                selected_tile_id: app.as_ref().and_then(|map| map.state.selection()),
                group_open: app.as_ref().is_some_and(|map| map.state.group().is_some()),
                visible_tiles: app.as_ref().map_or_else(String::new, |map| map.visible_tiles_diagnostic()),
                snapshot_children: format!("{:?}", app.as_ref().map(|map| map.snapshot.children(map.state.root())
                    .map(|entry| (entry.id, entry.path.clone(), entry.kind, entry.subtree_bytes)).collect::<Vec<_>>())),
                marks: workspace.selection.filesystem().len(),
                preview_tree_marks: app
                    .as_ref()
                    .map_or(0, |map| map.tree.selection().filesystem().len()),
                tracked: workspace.mark_evidence.len(),
                quarantined: if workspace.quarantine_all_marks {
                    workspace.selection.filesystem().len()
                } else {
                    workspace.quarantined_marks.len()
                },
                history_forward: workspace
                    .page_history
                    .target(super::HistoryDirection::Forward, Revision(0))
                    .is_ok(),
                capture_open: workspace.indexed_capture.is_some()
                    || workspace.multi_capture.is_some(),

                capture_phase: workspace.multi_capture.as_ref().map(|capture| format!(
                    "source_pending={} source_phase={:?} current_type_pending={} retained_type_pending={}",
                    capture.worker.is_some() && capture.proven_scopes.is_none(),
                    capture.worker.as_ref().map(source_proofs::ProofWorker::test_phase),
                    capture.types_generation.is_some() && capture.types_scope.is_none(),
                    capture.type_proof.is_some() && capture.retained_type_scopes.is_none(),
                )).or_else(|| workspace.indexed_capture.as_ref().map(|_| "single capture".to_owned())),
                review_source_admission_busy: workspace.proof_admission.is_busy(),
                summary_source_admission_busy: workspace.summary_source_admission.is_busy(),
                flags_changed: workspace.flags_changed,
                interest_blocked: workspace.interest_blocked,
                quarantine_all: workspace.quarantine_all_marks,
                source_jump_pending: workspace.source_jump.is_some(),

                review_open: workspace.indexed_review.is_some(),
                review_attempts: workspace.review_attempts,
                native_action_attempts: workspace.native_action_attempts,
                native_authorized_attempts: workspace.native_authorized_attempts,
                trusted_roots_count: workspace.trusted_cleanup_roots.len(),
                page_loading: workspace.page_loading,
                degraded: workspace.degraded_source.is_some(),
                help_open: app.as_ref().is_some_and(|map| map.help.is_open()),
                remote_tree_ready: app.as_ref().is_some_and(|map| map.remote_tree.is_some()),
                paged_phase: workspace.paged.as_ref().map(|feed| feed.proof_gate.test_phase()),
                paged_connected: workspace.paged_view.connected,
                paged_refreshing: workspace.paged_view.refreshing,
                paged_problem: workspace.paged_view.problem.clone(),
                paged_gap: format!("{:?}", workspace.gap_barrier),
                paged_pending: format!("{:?}", workspace.pending_page),
                paged_frame: format!("{:?}", workspace.paged_view.frame.as_ref().map(|frame| (&frame.request, frame.page.watermark))),
                viewport_scale_bits: app.as_ref().map(|map| map.state.viewport().scale().to_bits()),
                search_open: workspace.search_open,
                review_targets: workspace
                    .indexed_review
                    .as_ref()
                    .and_then(|modal| modal.host.terminal_test_target_count()),
                selection_counts: app.as_ref().and_then(MapApp::selection_test_counts),
                selection_apparent: app.as_ref().and_then(MapApp::selection_test_apparent),
                summary_active: workspace.summary_job.is_some(),
                summary_phase: workspace.summary_job.as_ref().map(|job| job.proof.test_phase()),
                types_ready: app.as_ref().is_some_and(|map| map.remote_types_ready),
                type_mark_feed_ready: workspace
                    .displayed_page
                    .as_ref()
                    .zip(workspace.paged.as_ref())
                    .is_some_and(|(frame, feed)| {
                        app.as_ref().is_some_and(|map| {
                            map.revision == Some(frame.page.watermark)
                                && map.types.as_ref().is_some_and(|panel| {
                                    let scope = panel.index().scope();
                                    scope.revision == map.revision
                                        && scope.source == frame.snapshot.root().path
                                })
                        }) && multi_feed_ready(
                            feed,
                            &feed.view.borrow(),
                            frame.page.watermark,
                            frame,
                        )
                    }),
                type_pending: workspace.type_pending.is_some(),
                input_context: app.as_ref().map(|map| format!("{:?}", map.context())),
                types_marked: app
                    .as_ref()
                    .and_then(|map| map.types.as_ref())
                    .map_or(0, |types| types.marked_keys().count()),
                unresolved_types: app.as_ref().map_or(0, |map| map.type_recovery.unresolved_count()),
                retained_types: workspace.type_marks.len(),
                type_mark_revisions: workspace.type_marks.revisions(),
                review_reasons: workspace
                    .indexed_review
                    .as_ref()
                    .map_or_else(Vec::new, |modal| modal.host.terminal_test_reasons()),
                review_docker: workspace
                    .indexed_review
                    .as_ref()
                    .and_then(|modal| modal.host.terminal_test_docker_marks()),
                multi_handoff_blocked: workspace.multi_handoff_blocked,
                summary_install_blocked: workspace.summary_install_blocked,
                summary_draw_cleared: workspace.summary_draw_cleared,
                multi_union_starts: workspace.multi_union_starts,
                search_ready: workspace.search_open
                    && workspace
                        .search
                        .as_ref()
                        .is_some_and(SearchPane::test_results_ready),
                review_closed: workspace
                    .indexed_review
                    .as_ref()
                    .is_some_and(|modal| modal.host.terminal_test_closed()),
                review_results_ready: workspace
                    .indexed_review
                    .as_ref()
                    .is_some_and(|modal| modal.host.terminal_test_results_ready()),
                observed_path_present: workspace.observed_path.as_ref().and_then(|path| {
                    app.as_ref()
                        .map(|map| map.snapshot.entries().any(|entry| &entry.path == path))
                }),
                review_state: workspace
                    .indexed_review
                    .as_ref()
                    .and_then(|modal| modal.host.terminal_test_state()),
                review_error: workspace
                    .indexed_review
                    .as_ref()
                    .and_then(|modal| modal.host.error())
                    .map(str::to_owned),
                review_phase: workspace
                    .indexed_review
                    .as_ref()
                    .map(|modal| modal.host.terminal_test_phase()),
                message: workspace.file_message.clone(),
                interest: workspace.paged.as_ref().and_then(PagedFeed::interest_token),
            };
            if previous_observation.as_ref() != Some(&observation)
                || Instant::now() >= next_observation
            {
                previous_observation = Some(observation.clone());
                next_observation = Instant::now() + Duration::from_millis(100);
                *workspace
                    .observer_last
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(observation.clone());
                let _ = observer.send(observation);
            }
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && let Some(crate::map::TileId::Entry(selected)) = map.state.selection()
            && workspace.invalidated_page_ids.contains(&selected)
        {
            map.state.clear_selection();
            dirty = true;
        }
        if let Some(workspace) = &mut workspace
            && let Some(seek) = &workspace.search_seek
            && let Some(result) = seek.job.poll()?
        {
            let seek = workspace.search_seek.take().expect("polled search seek");
            match result {
                Ok(paged_live::SeekResult::Found(request))
                    if app
                        .as_ref()
                        .is_some_and(|map| map.revision == Some(seek.revision)) =>
                {
                    if let Some(feed) = &workspace.paged {
                        feed.navigate(request.clone());
                        workspace.pending_page = Some(request);
                        workspace.page_transition = Some(PageTransition::Search {
                            revision: seek.revision,
                            entry: seek.entry,
                        });
                    }
                }
                _ => {
                    workspace.page_loading = false;
                    workspace.file_message = Some("Search result changed; search again".into());
                }
            }
            dirty = true;
        }
        if let Some(workspace) = &mut workspace {
            poll_refresh_probe(workspace, &mut app, &mut live_state, &mut dirty)?;
        }
        if let Some(workspace) = &mut workspace {
            poll_page_seek(workspace, &mut app, &mut live_state, &mut dirty)?;
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && let Some(tree) = &mut map.remote_tree
        {
            if let Some(job) = &workspace.tree_page
                && let Some((request, result)) = job.poll()?
            {
                workspace.tree_page = None;
                match result {
                    Ok(page) => {
                        let _ = tree.accept_page(&request, page);
                    }
                    Err(TreeWorkError::Changed) => {
                        if tree.request_is_current(&request) {
                            tree.fail_request(&request);
                            workspace.tree_requests.clear();
                            if let Some(feed) = &workspace.paged {
                                feed.refresh();
                            }
                            workspace.file_message = Some("Index changed; refreshing tree…".into());
                        }
                    }
                    Err(TreeWorkError::Other(error)) => {
                        tree.fail_request(&request);
                        workspace.file_message = Some(format!("Tree page unavailable: {error}"));
                    }
                }
                dirty = true;
            }
            workspace.tree_requests.extend(tree.pending_requests());
            workspace
                .tree_requests
                .retain(|request| tree.request_is_current(request));
            if workspace.tree_page.is_none()
                && let Some(request) = workspace.tree_requests.pop_front()
                && let Some(client) = workspace.client.clone()
            {
                workspace.tree_page = Some(Job::start(move || {
                    let result = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| TreeWorkError::Other(error.to_string()))
                        .and_then(|runtime| {
                            runtime
                                .block_on(paged_live::tree_directory(&client, &request))
                                .map_err(tree_work_error)
                        });
                    (request, result)
                })?);
            }
            if let Some(search) = &workspace.tree_search {
                if tree.pending_search() != Some(&search.request) {
                    search.cancel.store(true, Ordering::Relaxed);
                }
                if let Some(result) = search.job.poll()? {
                    let request = search.request.clone();
                    workspace.tree_search = None;
                    match result {
                        Ok(page) => {
                            let _ = tree.accept_search(&request, page);
                        }
                        Err(TreeWorkError::Changed) => {
                            if tree.pending_search() == Some(&request) {
                                tree.fail_search(&request);
                                if let Some(feed) = &workspace.paged {
                                    feed.refresh();
                                }
                                workspace.file_message =
                                    Some("Index changed; refreshing tree search…".into());
                            }
                        }
                        Err(TreeWorkError::Other(error)) => {
                            if tree.pending_search() == Some(&request) {
                                tree.fail_search(&request);
                                workspace.file_message =
                                    Some(format!("Tree search unavailable: {error}"));
                            }
                        }
                    }
                    dirty = true;
                }
            }
            if workspace.tree_search.is_none()
                && let Some(request) = tree.pending_search().cloned()
                && let Some(client) = workspace.client.clone()
            {
                let cancel = Arc::new(AtomicBool::new(false));
                let worker_cancel = Arc::clone(&cancel);
                let worker_request = request.clone();
                let job = Job::start(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| TreeWorkError::Other(error.to_string()))
                        .and_then(|runtime| {
                            runtime
                                .block_on(paged_live::tree_search(
                                    &client,
                                    &worker_request,
                                    &|| worker_cancel.load(Ordering::Relaxed),
                                ))
                                .map_err(tree_work_error)
                        })
                })?;
                workspace.tree_search = Some(TreeSearchJob {
                    request,
                    cancel,
                    job,
                });
            }
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && let Some(capture) = workspace.multi_capture.as_ref()
        {
            let browse = map.snapshot.entry(map.state.browse_root());
            let latest = workspace
                .paged
                .as_ref()
                .map(|feed| feed.view.borrow().clone());
            let current = browse.map(|browse| source_proofs::ProofFence {
                generation: workspace.selection_generation,
                types_generation: map
                    .types
                    .as_ref()
                    .map(super::types::TypePanel::mark_generation),
                revision: map.revision.unwrap_or(Revision(u64::MAX)),
                source: map.snapshot.root().path.clone(),
                source_object: map.snapshot.root().object,
                browse: browse.id,
                browse_object: browse.object,
            });
            let allowed = !workspace.flags_changed
                && workspace.gap_barrier.is_none()
                && !workspace.page_loading
                && workspace.source_jump.is_none()
                && !workspace.interest_blocked
                && (if capture.type_proof.is_some() {
                    type_ledger_matches(workspace, map)
                } else {
                    !has_prior_type_marks(map)
                })
                && workspace
                    .paged
                    .as_ref()
                    .zip(latest.as_ref())
                    .zip(workspace.displayed_page.as_ref())
                    .is_some_and(|((feed, latest), displayed)| {
                        multi_feed_ready(feed, latest, capture.fence.revision, displayed)
                    })
                && browse.is_some_and(|browse| {
                    capture
                        .scope
                        .matches(map.snapshot.root(), browse, capture.fence.revision)
                });
            let result = if allowed && capture.proven_scopes.is_none() {
                current
                    .as_ref()
                    .zip(latest.as_ref())
                    .and_then(|(current, latest)| {
                        latest.observed.and_then(|received| {
                            capture.worker.as_ref().map(|worker| {
                                worker.poll(
                                    current,
                                    map.revision.unwrap_or(Revision(u64::MAX)),
                                    received,
                                )
                            })
                        })
                    })
            } else if !allowed {
                Some(Err(io::Error::other("cleanup selection or scope changed")))
            } else {
                None
            };
            match result {
                Some(Ok(Some(Ok(scopes)))) => {
                    workspace
                        .multi_capture
                        .as_mut()
                        .expect("multi capture pending")
                        .proven_scopes = Some(scopes);
                    dirty = true;
                }
                Some(Ok(Some(Err(error)))) => {
                    if let Some(pending) = workspace.multi_capture.take()
                        && let Some(generation) = pending.types_generation
                        && let Some(worker) = &mut workspace.type_worker
                    {
                        worker.cancel_indexed_capture(generation);
                    }
                    workspace.file_message =
                        Some(format!("Multi-source review unavailable: {error}"));
                    dirty = true;
                }
                Some(Err(error)) => {
                    if let Some(pending) = workspace.multi_capture.take()
                        && let Some(generation) = pending.types_generation
                        && let Some(worker) = &mut workspace.type_worker
                    {
                        worker.cancel_indexed_capture(generation);
                    }
                    workspace.file_message =
                        Some(format!("Multi-source review cancelled: {error}"));
                    dirty = true;
                }
                _ => {}
            }
            if let Some(capture) = workspace.multi_capture.as_mut()
                && capture.retained_type_scopes.is_none()
                && let Some(worker) = capture.type_proof.as_mut()
            {
                match worker.poll() {
                    Ok(Some(scopes)) => {
                        capture.retained_type_scopes = Some(scopes);
                        dirty = true;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        workspace.multi_capture = None;
                        workspace.file_message =
                            Some(format!("File-type proof unavailable: {error}"));
                        dirty = true;
                    }
                }
            }
            if let Some(capture) = workspace.multi_capture.as_mut()
                && let Some(generation) = capture.types_generation
                && capture.types_scope.is_none()
                && let Some(event) = workspace
                    .type_worker
                    .as_ref()
                    .and_then(|worker| worker.try_result())
                && event.generation == generation
            {
                match event.outcome {
                    crate::file_type::RankedTypeOutcome::IndexedCapture(Ok(captured))
                        if browse.is_some_and(|browse| {
                            capture.scope.matches(
                                map.snapshot.root(),
                                browse,
                                capture.fence.revision,
                            ) && captured.scope.matches(
                                map.snapshot.root(),
                                browse,
                                capture.fence.revision,
                            )
                        }) =>
                    {
                        capture.types_scope = Some(crate::cleanup::IndexedScopeMarks {
                            root: captured.scope.source().clone(),
                            marks: captured.marks,
                        });
                    }
                    _ => {
                        workspace.multi_capture = None;
                        workspace.file_message =
                            Some("File-type marks could not be safely captured".into());
                    }
                }
                dirty = true;
            }
            if workspace.multi_capture.as_ref().is_some_and(|capture| {
                capture.proven_scopes.is_some()
                    && (capture.types_generation.is_none() || capture.types_scope.is_some())
                    && (capture.type_proof.is_none() || capture.retained_type_scopes.is_some())
            }) {
                #[cfg(test)]
                if let Some((entered, release)) = workspace.before_multi_handoff.take() {
                    if let Some(feed) = &workspace.paged {
                        let _ = entered.send((feed.test_updates(), Arc::clone(&feed.proof_gate)));
                    }
                    let _ = release.recv_timeout(Duration::from_secs(10));
                }
                if !multi_handoff_ready(workspace, map) {
                    #[cfg(test)]
                    {
                        workspace.multi_handoff_blocked = true;
                    }
                    workspace.multi_capture = None;
                    workspace.file_message =
                        Some("Index or selection changed before multi-source review".into());
                    dirty = true;
                } else {
                    #[cfg(test)]
                    {
                        workspace.multi_union_starts += 1;
                    }
                    let mut pending = workspace
                        .multi_capture
                        .take()
                        .expect("multi capture pending");
                    let mut scopes = pending.proven_scopes.take().expect("source proofs ready");
                    if let Some(types) = pending.types_scope.take() {
                        scopes.push(types);
                    }
                    if let Some(types) = pending.retained_type_scopes.take() {
                        scopes.extend(types);
                    }
                    let client = workspace.client.clone().expect("capture client");
                    let expected_docker = pending.docker.len() as u64;
                    let worker = super::cleanup_review::MixedReviewWorker::start_from_scopes(
                        super::cleanup_review::UnstagedUnionWorkerConfig {
                            directory: std::env::temp_dir(),
                            client: client.clone(),
                            scopes,
                            authorized_local_roots: workspace.trusted_cleanup_roots.clone(),
                            docker: super::cleanup_review::MixedDockerInput::Owned(pending.docker),
                            expected_docker,
                            engine: crate::docker::DockerEngine::default(),
                            refresh: super::cleanup_review::indexed_refresh_callback(client),
                            #[cfg(test)]
                            test_remove: workspace.multi_docker_remove.take(),
                            #[cfg(test)]
                            test_sessions: None,
                            #[cfg(test)]
                            test_stage_probe: None,
                            #[cfg(test)]
                            test_execution_probe: workspace.multi_execution_probe.clone(),
                        },
                    )?;
                    if let Some(proof) = &pending.type_proof {
                        let invalidator = worker.proof_invalidator();
                        #[cfg(test)]
                        let fired = Arc::clone(&workspace.multi_invalidator_fired);
                        if !proof.attach_invalidator(Arc::new(move || {
                            invalidator.invalidate();
                            #[cfg(test)]
                            fired.store(true, Ordering::Release);
                        })) {
                            worker.cancel();
                            workspace.file_message =
                                Some("Index changed before cleanup review; retry".into());
                            dirty = true;
                            continue;
                        }
                    }
                    workspace.indexed_review = Some(IndexedModal {
                        host: super::cleanup_review::IndexedReviewHost::new(worker),
                        scope: pending.scope,
                        multi_fence: Some(pending.fence),
                        type_proof: pending.type_proof,
                        input: pending.input,
                        help: pending.help,
                    });
                    dirty = true;
                }
            }
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && workspace.indexed_capture.as_ref().is_some_and(|capture| {
                !map.revision.is_some_and(|revision| {
                    map.snapshot
                        .entry(map.state.browse_root())
                        .is_some_and(|browse| {
                            capture.scope.matches(map.snapshot.root(), browse, revision)
                        })
                })
            })
        {
            let pending = workspace.indexed_capture.take().expect("capture pending");
            if let Some(worker) = &mut workspace.type_worker {
                worker.cancel_indexed_capture(pending.generation);
            }
            workspace.file_message = Some("Index changed before review; retry".into());
            dirty = true;
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && workspace.indexed_capture.is_some()
            && let Some(event) = workspace
                .type_worker
                .as_ref()
                .and_then(|worker| worker.try_result())
        {
            let pending = workspace.indexed_capture.take().expect("capture pending");
            if event.generation == pending.generation {
                match event.outcome {
                    crate::file_type::RankedTypeOutcome::IndexedCapture(Ok(captured))
                        if map.revision.is_some_and(|revision| {
                            map.snapshot
                                .entry(map.state.browse_root())
                                .is_some_and(|browse| {
                                    pending.accepts(
                                        event.generation,
                                        &captured.scope,
                                        map.snapshot.root(),
                                        browse,
                                        revision,
                                    )
                                })
                        }) =>
                    {
                        let client = workspace.client.clone().expect("capture client");
                        let expected_docker = pending.docker.len() as u64;
                        let config = super::cleanup_review::UnstagedMixedWorkerConfig {
                            directory: std::env::temp_dir(),
                            client: client.clone(),
                            marks: captured.marks,
                            root_identity: captured.scope.source().object,
                            local_root: workspace
                                .trusted_cleanup_roots
                                .iter()
                                .find(|root| root.matches_indexed(captured.scope.source()))
                                .cloned(),
                            docker: super::cleanup_review::MixedDockerInput::Owned(pending.docker),
                            expected_docker,
                            engine: crate::docker::DockerEngine::default(),
                            refresh: super::cleanup_review::indexed_refresh_callback(
                                client.clone(),
                            ),
                            reason: Box::new(|_| "Marked selection".into()),
                            #[cfg(test)]
                            test_remove: None,
                            #[cfg(test)]
                            test_probe: None,
                        };
                        let worker =
                            super::cleanup_review::MixedReviewWorker::start_from_marks(config)?;
                        let host = super::cleanup_review::IndexedReviewHost::with_initial_mode(
                            worker,
                            pending.mode,
                        );
                        workspace.indexed_review = Some(IndexedModal {
                            host,
                            scope: captured.scope,
                            multi_fence: None,
                            type_proof: None,
                            input: pending.input,
                            help: pending.help,
                        });
                    }
                    crate::file_type::RankedTypeOutcome::IndexedCapture(Err(error)) => {
                        workspace.file_message =
                            Some(format!("Indexed review unavailable: {error}"));
                    }
                    _ => workspace.file_message = Some("Index changed before review; retry".into()),
                }
            } else {
                workspace.indexed_capture = Some(pending);
            }
            dirty = true;
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && map.remote_tree.is_some()
            && workspace.indexed_capture.is_none()
            && workspace.multi_capture.is_none()
        {
            if !map.remote_types {
                map.enable_remote_types();
            }
            if let Some(event) = workspace
                .type_worker
                .as_ref()
                .and_then(|worker| worker.try_result())
                && let Some(TypePending {
                    generation,
                    key,
                    navigation,
                }) = workspace.type_pending.take()
                && event.generation == generation
            {
                match event.outcome {
                    crate::file_type::RankedTypeOutcome::Window(Ok(window)) if key.matches(map) => {
                        workspace.type_retry = None;
                        let cursors = (window.previous, window.next);
                        if map.install_remote_types_for_navigation(window.index, Some(&navigation))
                        {
                            workspace.type_cursors = Some(cursors);
                        }
                    }
                    crate::file_type::RankedTypeOutcome::Window(Err(error)) if key.matches(map) => {
                        map.remote_types_ready = false;
                        if workspace.retry_rank_failure(&key, &error) {
                            map.ranked_navigation = Some(navigation);
                        } else if matches!(error, crate::file_type::RemoteTypeError::Changed) {
                            workspace.type_failed = Some(key);
                            if let Some(feed) = &workspace.paged {
                                feed.refresh();
                            }
                            map.remote_types_message =
                                Some("Index changed; refreshing file types…".into());
                        } else {
                            workspace.type_failed = Some(key);
                            map.remote_types_message =
                                Some(format!("File types unavailable: {error}"));
                        }
                    }
                    _ => {}
                }
                dirty = true;
            }
            let source = map.snapshot.root().clone();
            let browse = map.snapshot.entry(map.state.browse_root()).cloned();
            if map.panels.visible(super::panels::Pane::Types)
                && let (Some(browse), Some(revision), Some(client)) =
                    (browse, map.revision, workspace.client.clone())
            {
                let key = TypeLoadKey {
                    source: source.path.clone(),
                    source_object: source.object,
                    browse: browse.id,
                    browse_object: browse.object,
                    revision,
                };
                if workspace
                    .type_failed
                    .as_ref()
                    .is_some_and(|failed| failed != &key)
                {
                    workspace.type_failed = None;
                }
                if workspace
                    .type_retry
                    .as_ref()
                    .is_some_and(|retry| retry != &key)
                {
                    workspace.type_retry = None;
                }
                let same_scope = map.types.as_ref().is_some_and(|panel| {
                    let scope = panel.index().scope();
                    panel.index().is_ranked()
                        && scope.root == browse.id
                        && scope.source == source.path
                        && scope.source_object == source.object
                        && scope.browse_path == browse.path
                        && scope.browse_object == browse.object
                });
                let current = map.types.as_ref().is_some_and(|panel| {
                    let scope = panel.index().scope();
                    panel.index().is_ranked()
                        && scope.revision == Some(revision)
                        && scope.root == browse.id
                        && scope.source == source.path
                        && scope.source_object == source.object
                        && scope.browse_path == browse.path
                        && scope.browse_object == browse.object
                });
                if !current {
                    map.remote_types_ready = false;
                }
                let requested_navigation = map.ranked_navigation.take();
                let navigation = requested_navigation.filter(|_| current).or_else(|| {
                    (!current
                        && workspace
                            .type_pending
                            .as_ref()
                            .is_none_or(|pending| pending.key != key)
                        && workspace.type_failed.as_ref() != Some(&key))
                    .then_some(super::types::RankedTypeNavigation {
                        page: super::types::RankedTypePage::First,
                        preferred: same_scope
                            .then(|| {
                                map.types
                                    .as_ref()
                                    .and_then(|panel| panel.selected().cloned())
                            })
                            .flatten(),
                    })
                });
                if let Some(navigation) = navigation {
                    use super::types::RankedTypePage;
                    let (previous, next) = workspace.type_cursors.clone().unwrap_or_default();
                    let target = match navigation.page {
                        RankedTypePage::First => Some((None, None, false)),
                        RankedTypePage::Previous if previous.is_some() => {
                            Some((None, previous, false))
                        }
                        RankedTypePage::Next if next.is_some() => Some((next, None, false)),
                        RankedTypePage::Last => Some((None, None, true)),
                        _ => {
                            if let Some(panel) = &mut map.types {
                                panel.clamp_ranked_edge(navigation.page);
                            }
                            dirty = true;
                            None
                        }
                    };
                    if let Some((after, before, last)) = target {
                        let (sort, search) = map.types.as_ref().map_or_else(
                            || map.type_recovery.preferences(&source, &browse),
                            |panel| (panel.sort(), panel.search().to_owned()),
                        );
                        let metric = crate::map::effective_metric(&browse, options.metric);
                        let request = crate::file_type::RankedTypeRequest {
                            source,
                            browse,
                            watermark: revision,
                            spec: crate::index::type_stage::TypeRankSpec {
                                metric,
                                sort: sort.into(),
                                search,
                                after,
                                before,
                                last,
                                limit: 256,
                            },
                        };
                        let worker = match &mut workspace.type_worker {
                            Some(worker) => worker,
                            slot @ None => slot.insert(start_ranked_worker(
                                client,
                                #[cfg(test)]
                                workspace.ranked_jobs_running.clone(),
                            )?),
                        };
                        let generation = if !current && same_scope {
                            if let Some(preferred) = navigation.preferred.clone() {
                                worker.request_window_preserving_focus(request, preferred)
                            } else {
                                worker.request_window(request)
                            }
                        } else {
                            worker.request_window(request)
                        };
                        workspace.type_pending = Some(TypePending {
                            generation,
                            key,
                            navigation,
                        });
                        map.remote_types_ready = false;
                    }
                }
            }
        }

        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && map.remote_tree.is_some()
        {
            let has_marks =
                !workspace.selection.filesystem().is_empty() || !workspace.type_marks.is_empty();
            let type_generation = workspace.type_marks.generation();
            let browse = map.snapshot.entry(map.state.browse_root());
            let current =
                browse
                    .zip(map.revision)
                    .map(|(browse, revision)| source_proofs::ProofFence {
                        generation: workspace.selection_generation,
                        types_generation: map
                            .types
                            .as_ref()
                            .map(super::types::TypePanel::mark_generation),
                        revision,
                        source: map.snapshot.root().path.clone(),
                        source_object: map.snapshot.root().object,
                        browse: browse.id,
                        browse_object: browse.object,
                    });
            let ready = !workspace.flags_changed
                && workspace.indexed_capture.is_none()
                && workspace.multi_capture.is_none()
                && workspace.indexed_review.is_none()
                && workspace.review.is_none()
                && workspace.gap_barrier.is_none()
                && !workspace.page_loading
                && workspace.source_jump.is_none()
                && !workspace.interest_blocked
                && type_ledger_matches(workspace, map)
                && current.as_ref().is_some_and(|fence| {
                    workspace
                        .paged
                        .as_ref()
                        .zip(workspace.displayed_page.as_ref())
                        .is_some_and(|(feed, frame)| {
                            multi_feed_ready(feed, &feed.view.borrow(), fence.revision, frame)
                        })
                });
            #[cfg(test)]
            let ready = ready && !workspace.test_hold_summary_start.load(Ordering::Acquire);
            let stale = workspace.summary_job.as_ref().is_some_and(|job| {
                !has_marks
                    || !ready
                    || current.as_ref() != Some(&job.fence)
                    || type_generation != job.type_generation
            });
            if stale {
                workspace.summary_job = None;
                map.pending_remote_selection(&workspace.selection, workspace.type_marks.len());
                dirty = true;
            }
            if ready && has_marks {
                if let (Some(job), Some(fence)) = (workspace.summary_job.as_mut(), current.as_ref())
                {
                    match job.proof.poll(fence, fence.revision, fence.revision) {
                        Ok(Some(summary)) => {
                            #[cfg(test)]
                            if workspace.type_marks.len() == 3
                                && let Some((entered, release)) =
                                    workspace.before_summary_install.take()
                            {
                                let feed = workspace.paged.as_ref().expect("ready feed");
                                let _ = entered
                                    .send((feed.test_updates(), Arc::clone(&feed.proof_gate)));
                                let _ = release.recv_timeout(Duration::from_secs(10));
                            }
                            let active = workspace.paged.as_ref().expect("ready feed");
                            let displayed = workspace.displayed_page.as_ref().expect("ready page");
                            let installed = job.proof.install_if_valid(
                                Arc::clone(&active.proof_gate),
                                || {
                                    multi_feed_ready(
                                        active,
                                        &active.view.borrow(),
                                        fence.revision,
                                        displayed,
                                    )
                                },
                                || map.install_remote_selection(&summary),
                            );
                            #[cfg(test)]
                            if installed
                                && workspace.type_marks.len() == 3
                                && let Some((entered, release)) =
                                    workspace.after_summary_install.take()
                            {
                                let feed = workspace.paged.as_ref().expect("ready feed");
                                let _ = entered
                                    .send((feed.test_updates(), Arc::clone(&feed.proof_gate)));
                                let _ = release.recv_timeout(Duration::from_secs(10));
                            }
                            if !installed {
                                #[cfg(test)]
                                {
                                    workspace.summary_install_blocked = true;
                                }
                                workspace.summary_failed =
                                    Some((job.key.clone(), job.type_generation));
                                workspace.summary_retry_at =
                                    Some(Instant::now() + Duration::from_secs(1));
                                workspace.summary_job = None;
                                map.pending_remote_selection(
                                    &workspace.selection,
                                    workspace.type_marks.len(),
                                );
                            }
                            dirty = true;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            workspace.summary_failed = Some((job.key.clone(), job.type_generation));
                            workspace.summary_retry_at =
                                Some(Instant::now() + Duration::from_secs(1));
                            workspace.file_message =
                                Some(format!("Selection summary unavailable: {error}"));
                            workspace.summary_job = None;
                            map.pending_remote_selection(
                                &workspace.selection,
                                workspace.type_marks.len(),
                            );
                            dirty = true;
                        }
                    }
                }
                if workspace.summary_job.is_none()
                    && let Some(fence) = current
                {
                    let key = SelectionKey {
                        generation: fence.generation,
                        revision: fence.revision,
                        root: fence.source.clone(),
                        root_object: fence.source_object,
                    };
                    let retry = workspace.summary_failed.as_ref()
                        != Some(&(key.clone(), type_generation))
                        || workspace
                            .summary_retry_at
                            .is_none_or(|at| Instant::now() >= at);
                    if retry {
                        match start_selection_proof(workspace, map, fence.clone()) {
                            Ok(proof) => {
                                workspace.summary_failed = None;
                                workspace.summary_retry_at = None;
                                workspace.summary_job = Some(SummaryJob {
                                    key,
                                    fence,
                                    type_generation,
                                    proof,
                                });
                            }
                            Err(error) => {
                                workspace.summary_failed = Some((key, type_generation));
                                workspace.summary_retry_at =
                                    Some(Instant::now() + Duration::from_secs(1));
                                workspace.file_message =
                                    Some(format!("Selection summary unavailable: {error}"));
                                dirty = true;
                            }
                        }
                    }
                }
            } else if !has_marks {
                workspace.summary_failed = None;
                workspace.summary_retry_at = None;
            }
        }
        if let Some(workspace) = &mut workspace {
            if workspace.candidates_open
                && let (Some(candidates), Some(map), Some(revision)) = (
                    &mut workspace.remote_candidates,
                    &app,
                    app.as_ref().and_then(|map| map.revision),
                )
                && let Some(browse) = map.snapshot.entry(map.state.browse_root())
            {
                match candidates.update(map.snapshot.root(), browse, revision) {
                    Ok(changed) => dirty |= changed,
                    Err(error) => {
                        workspace.file_message =
                            Some(format!("Indexed candidates unavailable: {error}"));
                        workspace.candidates_open = false;
                        workspace.remote_candidates = None;
                        dirty = true;
                    }
                }
            }
            if let Some(job) = &workspace.desktop_open
                && let Some(result) = job.poll()?
            {
                workspace.file_message = Some(match result {
                    Ok(()) => "Opened selected path on the desktop".into(),
                    Err(error) => format!("Desktop open failed: {error}"),
                });
                workspace.desktop_open = None;
                dirty = true;
            }
            dirty |= invalidate_unready_multi_modal(workspace, app.as_ref());
            if let Some(modal) = &mut workspace.indexed_review {
                let (changed, closed) = poll_indexed_modal(modal, app.as_ref());
                dirty |= changed;
                if closed {
                    workspace.indexed_review = None;
                }
            }
            if let Some(job) = &workspace.edit_refresh
                && let Some(updated) = job.poll()?
            {
                if let Some(map) = &mut app
                    && let Some((previous, snapshot)) = updated.snapshot
                {
                    map.apply_local_refresh(&previous, snapshot);
                }
                workspace.file_message = Some(updated.message);
                workspace.edit_refresh = None;
                dirty = true;
            }
            if let Some(job) = &workspace.volume_job
                && let Some(lines) = job.poll()?
            {
                workspace.volume = Some(VolumeView::new(lines, vim));
                workspace.volume_job = None;
                dirty = true;
            }
            if let Some(review) = &mut workspace.review {
                let executing = review.executing();
                let (changed, refreshed) = review.poll(&mut workspace.selection)?;
                if changed
                    && executing
                    && let Some(candidates) = &mut workspace.candidates
                {
                    candidates.invalidate_docker()?;
                }
                workspace.flags_changed |= changed && executing;
                if let Some(snapshot) = refreshed
                    && let Some(map) = &mut app
                {
                    map.replace_snapshot(snapshot);
                }
                dirty |= changed;
            }
            if let Some(candidates) = &mut workspace.candidates {
                let snapshot = workspace
                    .candidates_open
                    .then(|| app.as_ref().map(MapApp::shared_snapshot))
                    .flatten();
                dirty |= candidates.update(snapshot, app.as_ref().and_then(|map| map.revision))?;
            }
        }
        if let Some(workspace) = &mut workspace
            && let Some(search) = &mut workspace.search
        {
            dirty |= search.poll()?;
            if workspace.search_open
                && workspace.review.is_none()
                && workspace.indexed_capture.is_none()
                && workspace.indexed_review.is_none()
                && let Some((revision, selected, snapshot)) = search.take_flag()
            {
                toggle_path(
                    &mut workspace.selection,
                    &snapshot,
                    selected,
                    vec!["Indexed search result".into()],
                );
                workspace.flags_changed = true;
                workspace.search_source = Some((revision, Arc::new(snapshot)));
                dirty = true;
            }
            if workspace.search_open
                && workspace.review.is_none()
                && workspace.indexed_capture.is_none()
                && workspace.indexed_review.is_none()
                && !config_open
                && let Some((root, revision, selected, snapshot)) = search.take_jump()
            {
                let snapshot = Arc::new(snapshot);
                if workspace.paged.is_some() {
                    let entry = snapshot.entry(selected).cloned();
                    let same_root = app.as_ref().is_some_and(|map| {
                        map.snapshot.root().path == root && map.revision == Some(revision)
                    }) && entry.as_ref().is_none_or(|item| {
                        item.kind != crate::snapshot::EntryKind::Directory || item.parent.is_none()
                    });
                    if let (true, Some(entry), Some(client)) =
                        (same_root, entry.clone(), workspace.client.clone())
                    {
                        if let Some(directory) = entry.parent {
                            let path = root.clone();
                            let id = entry.id;
                            let job = Job::start(move || {
                                tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .map_err(|error| error.to_string())
                                    .and_then(|runtime| {
                                        runtime
                                            .block_on(paged_live::seek_child(
                                                &client, &path, directory, id, revision,
                                            ))
                                            .map_err(|error| error.to_string())
                                    })
                            })?;
                            workspace.search_seek = Some(SearchSeek {
                                entry,
                                revision,
                                job,
                            });
                            workspace.page_loading = true;
                            workspace.file_message = Some("Locating indexed search result…".into());
                            workspace.search_open = false;
                            dirty = true;
                        } else if let Some(map) = &mut app {
                            map.jump(entry.id);
                            workspace.search_open = false;
                            dirty = true;
                        }
                    } else if let (Some(entry), Some(client)) = (entry, workspace.client.clone()) {
                        let source = snapshot.root().clone();
                        if source.path != root {
                            search.jump_changed();
                        } else {
                            let selected = entry.clone();
                            let job = Job::start(move || {
                                tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .map_err(|error| error.to_string())
                                    .and_then(|runtime| {
                                        runtime
                                            .block_on(paged_live::prepare_source_jump(
                                                &client, &source, &selected, revision,
                                            ))
                                            .map_err(|error| error.to_string())
                                    })
                            })?;
                            workspace.source_jump = Some(SourceJump::Preparing {
                                entry: Some(entry),
                                warning: None,
                                job,
                            });
                            workspace.page_loading = true;
                            workspace.file_message = Some("Verifying the selected source…".into());
                            workspace.search_open = false;
                            dirty = true;
                        }
                    } else {
                        search.jump_changed();
                    }
                    continue;
                }
                let same_root = app
                    .as_ref()
                    .is_some_and(|map| map.snapshot.root().path == root);
                if !same_root && let Some(client) = &workspace.client {
                    drop(workspace.feed.take());
                    workspace.feed = Some(LiveFeed::start(
                        client.clone(),
                        root.clone(),
                        root.clone(),
                        interval,
                    )?);
                    live_state = LiveView {
                        snapshot: Some(snapshot.clone()),
                        revision: Some(revision),
                        catching_up: true,
                        ..LiveView::default()
                    };
                }
                let target = if same_root {
                    let latest = live_state
                        .snapshot
                        .clone()
                        .unwrap_or_else(|| snapshot.clone());
                    let same_entry = snapshot
                        .entry(selected)
                        .zip(latest.entry(selected))
                        .is_some_and(|(before, after)| {
                            before.path == after.path
                                && before.kind == after.kind
                                && before.object == after.object
                        });
                    if !same_entry {
                        search.jump_changed();
                        dirty = true;
                        continue;
                    }
                    latest
                } else {
                    snapshot
                };
                if let Some(map) = &mut app {
                    if same_root {
                        map.replace_snapshot(target);
                    } else if let Some((previous_root, history)) =
                        map.switch_root(target, workspace.maps.remove(&root))
                    {
                        workspace.maps.insert(previous_root, history);
                    }
                } else if let Some(renderer) = live_renderer.take() {
                    let mut map = MapApp::shared(target, options, renderer);
                    map.input
                        .set_workspace_available(true, workspace.client.is_some());
                    map.set_vim(vim);
                    map.set_config_available(configuration.is_some());
                    map.input.set_types_available(true);
                    app = Some(map);
                }
                if let Some(map) = &mut app {
                    map.revision = live_state.revision.or(Some(revision));
                    map.jump(selected);
                }
                workspace.search_open = false;
                dirty = true;
            }
        }
        let pane = surface(app.as_ref(), workspace.as_ref(), config_open);
        if previous_pane != Some(pane) {
            metrics::enter(pane);
            previous_pane = Some(pane);
        }
        let endpoint = workspace.as_ref().and_then(|workspace| {
            workspace
                .feed
                .as_ref()
                .map(|feed| feed.endpoint.clone())
                .or_else(|| {
                    workspace
                        .paged
                        .as_ref()
                        .and_then(|_| workspace.client.as_ref().map(Client::endpoint))
                })
        });
        let now = Instant::now();
        if dirty {
            redraw_gate.changed();
        }
        if dirty && redraw_gate.take_ready(now) {
            let paged_preview = workspace.as_ref().and_then(|workspace| {
                workspace
                    .paged_view
                    .preview
                    .as_ref()
                    .and_then(|(_, snapshot)| {
                        app.as_ref()
                            .filter(|map| preview_matches_displayed_directory(map, snapshot))
                            .map(|_| Arc::clone(snapshot))
                    })
            });
            match (paged_preview, palette) {
                (Some(snapshot), Some(current_palette)) => {
                    if paged_preview_palette != Some(current_palette) || paged_preview_app.is_none()
                    {
                        let mut preview_options = options;
                        sync_options_theme(&mut preview_options, current_palette);
                        preview_options.read_only = true;
                        paged_preview_app = Some(MapApp::shared(
                            snapshot,
                            preview_options,
                            TerminalMapSource::new(current_palette),
                        ));
                        paged_preview_palette = Some(current_palette);
                    } else if let Some(preview) = &mut paged_preview_app {
                        preview.replace_snapshot(snapshot);
                    }
                }
                _ => {
                    paged_preview_app = None;
                    paged_preview_palette = None;
                }
            }
            if let (Some(snapshot), Some(app)) = (
                local_scan_state
                    .as_ref()
                    .and_then(|state| state.snapshot.clone()),
                app.as_mut(),
            ) && !local_snapshot_applied
                .as_ref()
                .is_some_and(|previous| Arc::ptr_eq(previous, &snapshot))
            {
                app.replace_snapshot(Arc::clone(&snapshot));
                if let Some(directory) = workspace
                    .as_ref()
                    .and_then(|workspace| workspace.local_scan.as_ref())
                    .and_then(|feed| feed.take_handoff_focus(&snapshot))
                {
                    app.state = super::MapState::new(&snapshot);
                    if directory != app.state.root() && !app.state.promote(&snapshot, directory) {
                        return Err("the selected direct MFT directory is unavailable".into());
                    }
                }
                local_snapshot_applied = Some(snapshot);
            }
            if let Some(snapshot) = live_state.snapshot.clone() {
                if let Some(app) = &mut app {
                    app.replace_snapshot(snapshot);
                    app.revision = live_state.revision;
                } else if let Some(renderer) = live_renderer.take() {
                    let mut map = MapApp::shared(snapshot, options, renderer);
                    if let Some(initial) = workspace
                        .as_mut()
                        .and_then(|workspace| workspace.initial_local_directory.take())
                    {
                        let directory = initial.directory.id;
                        let snapshot = map.shared_snapshot();
                        if directory != map.state.root() && !map.state.promote(&snapshot, directory)
                        {
                            return Err("the requested indexed directory is unavailable".into());
                        }
                    }
                    map.set_vim(vim);
                    map.set_config_available(configuration.is_some());
                    map.input.set_workspace_available(true, true);
                    map.input.set_types_available(true);
                    map.revision = live_state.revision;
                    map.help = std::mem::take(&mut waiting_help);
                    app = Some(map);
                }
            }
            if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
                && workspace.paged.is_some()
                && workspace.initial_local_directory.is_none()
                && let (Some(revision), Some(browse)) = (
                    map.revision,
                    map.snapshot.entry(map.state.browse_root()).cloned(),
                )
            {
                map.mark_indexed_page();
                map.input.set_pages_available(true);
                if !map.remote_types {
                    map.enable_remote_types();
                }
                if map.remote_types
                    && map.types.as_ref().is_none_or(|panel| {
                        let scope = panel.index().scope();
                        scope.revision != Some(revision)
                            || scope.root != browse.id
                            || scope.browse_path != browse.path
                            || scope.browse_object != browse.object
                            || scope.source != map.snapshot.root().path
                            || scope.source_object != map.snapshot.root().object
                    })
                {
                    map.remote_types_ready = false;
                }
                if workspace
                    .tree_rebuild_after
                    .is_some_and(|required| revision >= required)
                {
                    map.remote_tree = None;
                    workspace.tree_rebuild_after = None;
                }
                if workspace.tree_rebuild_after.is_none() {
                    if let Some(tree) = &mut map.remote_tree {
                        if tree.revision() != revision {
                            let _ = tree.reset_revision(browse, revision);
                            workspace.tree_requests.clear();
                        }
                    } else if let Ok(tree) = super::tree::remote::RemoteTree::new_in_root(
                        map.snapshot.root().path.clone(),
                        browse,
                        revision,
                        options.metric,
                    ) {
                        map.remote_tree = Some(tree);
                    }
                }
            }
            if let Some(workspace) = &mut workspace {
                if workspace.flags_changed {
                    workspace.selection_generation = workspace.selection_generation.wrapping_add(1);
                }
                if let Some(candidates) = &mut workspace.candidates
                    && (workspace.flags_changed || candidates.flags_dirty)
                {
                    candidates.update_flags(&workspace.selection);
                }
                if let Some(map) = &mut app {
                    refresh_selection_display(workspace, map);
                }
                if let Some(search) = &mut workspace.search
                    && workspace.flags_changed
                {
                    search.set_flags(workspace.selection.filesystem().to_vec());
                }
                workspace.flags_changed = false;
            }
            if let (Some(workspace), Some(map)) = (&mut workspace, &mut app) {
                let invalid = workspace.summary_job.as_ref().is_some_and(|job| {
                    if !job.proof.is_installed() {
                        return false;
                    }
                    let scope_matches = !workspace.flags_changed
                        && workspace.selection_generation == job.fence.generation
                        && workspace.type_marks.generation() == job.type_generation
                        && map.revision == Some(job.fence.revision)
                        && map.snapshot.root().path == job.fence.source
                        && map.snapshot.root().object == job.fence.source_object
                        && map
                            .snapshot
                            .entry(map.state.browse_root())
                            .is_some_and(|browse| {
                                browse.id == job.fence.browse
                                    && browse.object == job.fence.browse_object
                            });
                    !scope_matches
                        || !workspace
                            .paged
                            .as_ref()
                            .zip(workspace.displayed_page.as_ref())
                            .is_some_and(|(active, displayed)| {
                                job.proof.install_if_valid(
                                    Arc::clone(&active.proof_gate),
                                    || {
                                        multi_feed_ready(
                                            active,
                                            &active.view.borrow(),
                                            job.fence.revision,
                                            displayed,
                                        )
                                    },
                                    || {},
                                )
                            })
                });
                if invalid {
                    #[cfg(test)]
                    {
                        workspace.summary_draw_cleared = true;
                    }
                    workspace.summary_job = None;
                    map.pending_remote_selection(&workspace.selection, workspace.type_marks.len());
                }
            }
            metrics::render(pane, || {
                terminal.try_draw(|frame| -> io::Result<()> {
                let current = frame.area();
                if current != area {
                    area = current;
                    aspect = cell_aspect(area.width, area.height);
                }
                let result = if let Some(view) = config_view.as_mut().filter(|_| config_open) {
                    view.draw(frame);
                    Ok(())
                } else {
                    body = area;
                    if let Some(endpoint) = &endpoint {
                        let cached_disconnect = live_state.problem.is_some() && app.is_some();
                        body = live_layout(area, cached_disconnect);
                        let displayed = app.as_ref().and_then(|map| map.revision);
                        let mut status = live_state.status_with_loading(displayed, scan_frame, options.glyphs == crate::map::Glyphs::Utf8);
                        if live_state.snapshot.is_none() && displayed.is_some() {
                            status.push_str(" | cached map is stale");
                        }
                        let status = crate::map::escape_label(std::ffi::OsStr::new(&status), options.glyphs);
                        frame.render_widget(Paragraph::new(status), Rect::new(area.x, area.y, area.width, area.height.min(1)));
                        if cached_disconnect && area.height >= 2 {
                            let hint = format!("{endpoint} | Start the zdirstat daemon or run zdirstat server");
                            frame.render_widget(Paragraph::new(hint), Rect::new(area.x, area.y + 1, area.width, 1));
                        }
                    }
                    if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.unresolved_types.is_some()) {
                        let view = workspace.unresolved_types.as_mut().expect("unavailable marks view");
                        draw_unresolved_types(frame, body, view, &workspace.selection, options.glyphs);
                        let style = palette.expect("workspace palette").ratatui(crate::map::StyleRole::Panel);
                        view.help.set_key_style(palette.expect("workspace palette").shortcut_ratatui());
                        view.help.draw(body, frame.buffer_mut(), style, &view.input, Context::UnresolvedTypes);
                        Ok(())
                    } else if let Some(modal) = workspace.as_mut().and_then(|workspace| workspace.indexed_review.as_mut()) {
                        let style = palette.expect("workspace palette").ratatui(crate::map::StyleRole::Panel);
                        modal.host.draw(body, frame.buffer_mut(), style, options.glyphs);
                        modal.help.set_key_style(palette.expect("workspace palette").shortcut_ratatui());
                        modal.help.draw(body, frame.buffer_mut(), style, &modal.input, modal.host.context());
                        Ok(())
                    } else if let Some(capture) = workspace.as_mut().and_then(|workspace| workspace.multi_capture.as_mut()) {
                        let style = palette.expect("workspace palette").ratatui(crate::map::StyleRole::Panel);
                        frame.render_widget(Paragraph::new("Preparing multi-source review…  Esc Cancel".colorize_shortcuts(&capture.input, Context::CleanupProgress, palette.expect("workspace palette").shortcut_ratatui())).style(style), body);
                        capture.help.set_key_style(palette.expect("workspace palette").shortcut_ratatui());
                        capture.help.draw(body, frame.buffer_mut(), style, &capture.input, Context::CleanupProgress);
                        Ok(())
                    } else if let Some(capture) = workspace.as_mut().and_then(|workspace| workspace.indexed_capture.as_mut()) {
                        let style = palette.expect("workspace palette").ratatui(crate::map::StyleRole::Panel);
                        frame.render_widget(Paragraph::new("Preparing indexed review…  Esc Cancel".colorize_shortcuts(&capture.input, Context::CleanupProgress, palette.expect("workspace palette").shortcut_ratatui())).style(style), body);
                        capture.help.set_key_style(palette.expect("workspace palette").shortcut_ratatui());
                        capture.help.draw(body, frame.buffer_mut(), style, &capture.input, Context::CleanupProgress);
                        Ok(())
                    } else if let Some(review) = workspace.as_mut().and_then(|workspace| workspace.review.as_mut()) {
                        if review.keyboard() && let Some(app) = &mut app {
                            app.draw_in(frame, body, aspect).map_err(io::Error::other)?;
                        }
                        review.draw(frame, body, palette.expect("workspace palette"), options.glyphs);
                        Ok(())
                    } else if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.volume_open) {
                        if let Some(volume) = &mut workspace.volume {
                            volume.draw(frame, body, palette.expect("workspace palette"));
                        } else {
                            frame.render_widget(Paragraph::new("Inspecting volumes…  Esc Back".colorize_shortcuts(&Input::new(false), Context::Volumes, palette.expect("workspace palette").shortcut_ratatui())), body);
                        }
                        Ok(())
                    } else if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.candidates_open) {
                        if let Some(candidates) = &mut workspace.remote_candidates {
                            candidates.draw(frame, body, palette.expect("workspace palette"), options.glyphs, &workspace.selection);
                        } else if let Some(candidates) = &mut workspace.candidates {
                            candidates.draw(frame, body, palette.expect("workspace palette"), options.glyphs, &workspace.selection);
                        }
                        let help_open = workspace.remote_candidates.as_ref().is_some_and(RemoteCandidates::help_open)
                            || workspace.candidates.as_ref().is_some_and(Candidates::help_open);
                        draw_candidate_message(frame, body, options.glyphs, workspace.file_message.as_deref(), help_open);
                        Ok(())
                    } else if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.search_open) {
                        if let (Some(search), Some(palette)) = (&mut workspace.search, palette) {
                            search.draw(frame, body, palette, options.glyphs);
                        }
                        Ok(())
                    } else if let Some(app) = &mut app {
                        if let Some(preview) = &mut paged_preview_app
                            && let Some((committed, label, preview_area)) = paged_preview_layout(body)
                        {
                            body = committed;
                            draw_paged_preview(frame, app, preview, committed, label, preview_area, aspect)?;
                        } else {
                            app.draw_in(frame, body, aspect).map_err(io::Error::other)?;
                        }
                        if let Some(workspace) = workspace.as_ref()
                            && let Some(text) = local_status_line(local_scan_state.as_ref(), workspace.local_provider, workspace.local_fallback_reason, workspace.file_message.as_deref(), scan_frame, options.glyphs)
                            && body.height > 0
                        {
                            let row = Rect::new(body.x, body.bottom() - 1, body.width, 1);
                            frame.render_widget(ratatui::widgets::Clear, row);
                            frame.render_widget(Paragraph::new(text), row);
                        }
                        Ok(())
                    } else if let Some(endpoint) = &endpoint {
                        let hint = format!("{endpoint}\nStart the installed zdirstat daemon or run zdirstat server.\nq / Esc Close  ? Help");
                        let key_style = palette.expect("workspace palette").shortcut_ratatui();
                        let lines = hint.lines().map(|line| line.colorize_shortcuts(&waiting_input, Context::Map, key_style)).collect::<Vec<_>>();
                        frame.render_widget(Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }), body);
                        let style = palette.expect("workspace palette").ratatui(crate::map::StyleRole::Panel);
                        waiting_help.set_key_style(palette.expect("workspace palette").shortcut_ratatui());
                        waiting_help.draw(body, frame.buffer_mut(), style, &waiting_input, Context::Map);
                        Ok(())
                    } else {
                        Ok(())
                    }
                };
                if let Some(popup) = workspace.as_ref().and_then(|workspace| workspace.popup.as_ref()) {
                    popup.draw(area, frame.buffer_mut());
                }
                result
            })
            })?;
            if let Some(map) = &app {
                let title = map.terminal_title();
                if title != previous_title {
                    if io::stdout().is_terminal() {
                        execute!(io::stdout(), terminal::SetTitle(&title))?;
                    }
                    previous_title = title;
                }
            }
            if endpoint.is_some() && !config_open {
                metrics::displayed(app.as_ref().and_then(|map| map.revision));
            }
            dirty = false;
            if std::mem::take(&mut requested) {
                reader.as_mut().expect("reader active").request()?;
            }
        }
        let delay = if dirty {
            redraw_gate.delay(Instant::now())
        } else {
            None
        };
        let delay = if endpoint.is_some()
            || local_scan_state
                .as_ref()
                .is_some_and(|state| state.active || state.following)
            || app.as_ref().is_some_and(|map| map.tree.cleanup_pending())
            || workspace.as_ref().is_some_and(|workspace| {
                workspace.paged.is_some()
                    || workspace.search_open
                    || workspace.multi_capture.is_some()
                    || workspace.tree_page.is_some()
                    || workspace.tree_search.is_some()
                    || workspace.type_pending.is_some()
                    || workspace.summary_job.is_some()
                    || workspace.page_seek.is_some()
                    || workspace.volume_job.is_some()
                    || workspace.edit_refresh.is_some()
                    || workspace.desktop_open.is_some()
                    || workspace.review.as_ref().is_some_and(Review::busy)
                    || workspace
                        .candidates
                        .as_ref()
                        .is_some_and(Candidates::pending)
            }) {
            Some(delay.map_or(BACKGROUND_POLL, |delay| delay.min(BACKGROUND_POLL)))
        } else {
            delay
        };
        let deadline = delay.map(|delay| Instant::now() + delay);
        let (event, theme) = reader.as_mut().expect("reader active").read(deadline)?;
        if let Some(theme) = theme {
            if let Some(map) = &mut app {
                map.set_theme(theme);
            }
            if let Some(renderer) = &mut live_renderer {
                renderer.set_theme(theme);
            }
            if options.theme != super::Theme::Monochrome {
                options.theme = theme.into();
            }
            if let Some((_, _, palette)) = &mut configuration {
                palette.theme = theme;
            }
            if let Some(palette) = &mut palette {
                palette.theme = theme;
            }
            if let Some(view) = &mut config_view {
                view.set_theme(theme);
            }
            dirty = true;
        }
        let Some(event) = event else {
            continue;
        };
        #[cfg(test)]
        {
            processed_inputs += 1;
        }
        if event == Event::FocusGained {
            reader.as_mut().expect("reader active").request()?;
        }
        let kind = metrics::event_kind(&event);
        if let Some(workspace) = &mut workspace
            && let Some(mut view) = workspace.unresolved_types.take()
        {
            use super::Direction;
            use crossterm::event::{MouseButton, MouseEventKind};
            if view
                .help
                .event(&mut view.input, &event, Context::UnresolvedTypes)
                .is_some()
            {
                workspace.unresolved_types = Some(view);
                dirty = true;
                continue;
            }
            let mut close = false;
            let total = workspace
                .selection
                .filesystem()
                .len()
                .saturating_add(view.rows.len());
            let previous_selected = view.selected;
            let action = match &event {
                Event::Key(key) => view.input.resolve(*key, Context::UnresolvedTypes),
                Event::Mouse(mouse)
                    if options.mouse
                        && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                        && body.height >= 2
                        && mouse.row == body.bottom() - 1
                        && mouse.column >= body.x
                        && mouse.column < body.right()
                        && usize::from(mouse.column - body.x)
                            < unicode_width::UnicodeWidthStr::width(
                                format!(
                                    "{} Unmark",
                                    view.input
                                        .key_label(Context::UnresolvedTypes, Action::ToggleMark)
                                )
                                .as_str(),
                            ) =>
                {
                    Some(Action::ToggleMark)
                }
                _ => None,
            };
            if let Some(action) = action {
                match action {
                    Action::Escape | Action::ToggleTypes => close = true,
                    Action::Move(Direction::Up) => view.selected = view.selected.saturating_sub(1),
                    Action::Move(Direction::Down) => {
                        view.selected = (view.selected + 1).min(total.saturating_sub(1))
                    }
                    Action::PageUp => {
                        view.selected = view
                            .selected
                            .saturating_sub(usize::from(body.height.saturating_sub(2)).max(1))
                    }
                    Action::PageDown => {
                        view.selected = view
                            .selected
                            .saturating_add(usize::from(body.height.saturating_sub(2)).max(1))
                            .min(total.saturating_sub(1))
                    }
                    Action::Move(Direction::Left) => {
                        view.horizontal = view.horizontal.saturating_sub(4)
                    }
                    Action::Move(Direction::Right) => {
                        view.horizontal = view.horizontal.saturating_add(4)
                    }
                    Action::First => view.selected = 0,
                    Action::Last => view.selected = total.saturating_sub(1),
                    Action::ToggleMark => {
                        if body.height < 3 || body.width < 4 {
                            view.message = Some("Resize to manage marks".into());
                            workspace.unresolved_types = Some(view);
                            dirty = true;
                            continue;
                        }
                        if let Some(map) = &mut app {
                            unmark_unresolved(workspace, map, &mut view);
                        }
                    }
                    _ => {}
                }
            } else if let Event::Mouse(mouse) = event
                && options.mouse
                && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && mouse.column >= body.x
                && mouse.column < body.right()
                && mouse.row > body.y
                && mouse.row < body.bottom().saturating_sub(1)
            {
                let height = usize::from(body.height.saturating_sub(2));
                let start = view.selected.saturating_sub(height.saturating_sub(1));
                let index = start.saturating_add(usize::from(mouse.row - body.y - 1));
                if index < total {
                    view.selected = index;
                }
            }
            if view.selected != previous_selected || matches!(event, Event::Resize(..)) {
                view.displayed = None;
            }
            if close {
                if let Some(map) = &mut app {
                    map.reset_input();
                }
            } else {
                workspace.unresolved_types = Some(view);
            }
            dirty = true;
            continue;
        }
        // The recovery view is also reachable after an ordinary replay gap:
        // a quarantined path may have disappeared from every current page.
        if let (Some(workspace), Some(map), Event::Key(key)) = (&mut workspace, &mut app, &event)
            && !config_open
            && !workspace.search_open
            && !workspace.candidates_open
            && !workspace.volume_open
            && workspace.indexed_review.is_none()
            && workspace.review.is_none()
            && workspace.indexed_capture.is_none()
            && workspace.multi_capture.is_none()
            && !map.help.is_open()
            && map.overlay.is_none()
            && map.list.is_none()
            && map.tree.editor.is_none()
            && map.tree.review.is_none()
            && map.context() == Context::Map
            && map.panels.focus() == super::panels::Pane::Map
            && map.input.unavailable_marks_action(*key) == Some(Action::ManageUnavailableMarks)
        {
            let mut input = Input::new(vim);
            input.set_types_available(true);
            let rows = map.type_recovery.unresolved_rows();
            map.reset_input();
            workspace.unresolved_types = Some(UnresolvedTypes {
                rows,
                selected: 0,
                horizontal: 0,
                message: None,
                input,
                help: ShortcutHelp::default(),
                displayed: None,
            });
            dirty = true;
            continue;
        }
        if workspace
            .as_ref()
            .is_some_and(|workspace| workspace.degraded_source.is_some())
        {
            use crossterm::event::KeyCode;
            let workspace_modal = workspace.as_ref().is_some_and(|workspace| {
                workspace.search_open
                    || workspace.candidates_open
                    || workspace.volume_open
                    || workspace.indexed_review.is_some()
                    || workspace.review.is_some()
                    || workspace.indexed_capture.is_some()
                    || workspace.multi_capture.is_some()
            });
            let map_modal = app.as_ref().is_some_and(|map| {
                map.help.is_open()
                    || map.overlay.is_some()
                    || map.list.is_some()
                    || map.tree.editor.is_some()
                    || map.tree.review.is_some()
            });
            let plain_map = !config_open
                && !workspace_modal
                && !map_modal
                && app.as_ref().is_some_and(|map| {
                    map.context() == Context::Map && map.panels.focus() == super::panels::Pane::Map
                });
            if plain_map
                && matches!(event, Event::Key(key) if key.code == KeyCode::F(3) && key.modifiers.is_empty())
                && let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            {
                let mut input = Input::new(vim);
                input.set_types_available(true);
                let rows = map.type_recovery.unresolved_rows();
                map.reset_input();
                workspace.unresolved_types = Some(UnresolvedTypes {
                    rows,
                    selected: 0,
                    horizontal: 0,
                    message: None,
                    input,
                    help: ShortcutHelp::default(),
                    displayed: None,
                });
                dirty = true;
                continue;
            }
            if plain_map
                && let Event::Mouse(mouse) = event
                && let Some(map) = &mut app
            {
                if workspace.as_ref().is_some_and(|workspace| {
                    !workspace.page_loading && workspace.gap_barrier.is_none()
                }) && matches!(map.read_only_mouse(mouse, body), Outcome::Redraw)
                {
                    dirty = true;
                }
                continue;
            }
            if plain_map
                && let (Some(workspace), Event::Key(key)) = (&mut workspace, &event)
                && key.code == KeyCode::Esc
                && key.modifiers.is_empty()
                && workspace.source_jump.is_some()
            {
                cancel_source_jump(workspace);
                workspace.page_loading = false;
                workspace.file_message = Some("Source switch cancelled".into());
                dirty = true;
                continue;
            }
            if plain_map
                && let (Some(workspace), Some(map), Event::Key(key)) =
                    (&mut workspace, &app, &event)
                && let Some(feed) = workspace.local_scan.as_ref()
                && feed.is_remote_refresh()
                && let Some(action) = map.input.map_page_action(*key)
                && matches!(action, Action::PageUp | Action::PageDown)
                && feed.browse_remote_page(action == Action::PageDown)
            {
                workspace.file_message = Some("Loading provisional page...".into());
                dirty = true;
                continue;
            }
            if plain_map
                && let (Some(workspace), Some(map), Event::Key(key)) =
                    (&mut workspace, &app, &event)
                && !workspace.page_loading
                && workspace.gap_barrier.is_none()
                && workspace.source_jump.is_none()
                && let Some(action) = map.input.root_action(Context::Map, *key)
                && workspace.source_roots.len() > 1
                && let Some(index) = workspace
                    .source_roots
                    .iter()
                    .position(|root| *root == map.snapshot.root().path)
            {
                if workspace.retired_paged.as_ref().is_some_and(|worker| {
                    worker
                        .0
                        .as_ref()
                        .is_some_and(|thread| !thread.is_finished())
                }) {
                    workspace.file_message =
                        Some("Previous source is still stopping; try again".into());
                } else {
                    drop(workspace.retired_paged.take());
                    let count = workspace.source_roots.len();
                    let next = if action == Action::NextRoot {
                        (index + 1) % count
                    } else {
                        (index + count - 1) % count
                    };
                    let root = workspace.source_roots[next].clone();
                    start_fresh_source(workspace, root, None)?;
                }
                dirty = true;
                continue;
            }
            if plain_map
                && let (Some(workspace), Some(map), Event::Key(key)) =
                    (&mut workspace, &app, &event)
                && workspace.gap_barrier.is_none()
                && !workspace.page_loading
                && let (Some(frame), Some(feed), Some(revision)) =
                    (&workspace.displayed_page, &workspace.paged, map.revision)
            {
                let (after, before) = match map.input.map_page_action(*key) {
                    Some(Action::PageDown) => (frame.page.next, None),
                    Some(Action::PageUp) => (None, frame.page.previous),
                    _ => (None, None),
                };
                if after.is_some() || before.is_some() {
                    let directory = frame.page.directory.entry.id;
                    let request = crate::api::DirectoryRequest {
                        root: frame.snapshot.root().path.clone(),
                        directory: Some(directory),
                        after,
                        before,
                        limit: 256,
                        watermark: None,
                    };
                    feed.navigate(request.clone());
                    workspace.pending_page = Some(request);
                    workspace.page_transition = Some(PageTransition::ReadOnlyBrowse {
                        directory,
                        source: map.snapshot.root().path.clone(),
                        from: map.state.root(),
                        revision,
                    });
                    workspace.page_loading = true;
                    workspace.file_message = Some("Loading read-only page...".into());
                    dirty = true;
                    continue;
                }
            }
            if plain_map
                && matches!(event, Event::Key(key) if key.code == KeyCode::Esc && key.modifiers.is_empty())
                && let (Some(workspace), Some(map)) = (&mut workspace, &app)
                && matches!(
                    workspace.page_transition,
                    Some(PageTransition::ReadOnlyBrowse { .. })
                )
                && let (Some(feed), Some(frame), Some(revision)) =
                    (&workspace.paged, &workspace.displayed_page, map.revision)
            {
                let request = frame.request.clone();
                feed.navigate(request.clone());
                workspace.pending_page = Some(request);
                workspace.page_transition = Some(PageTransition::ReadOnlyBrowse {
                    directory: map.state.root(),
                    source: map.snapshot.root().path.clone(),
                    from: map.state.root(),
                    revision,
                });
                workspace.file_message = Some("Cancelling read-only navigation...".into());
                dirty = true;
                continue;
            }
            let group_action = plain_map && app.as_ref().is_some_and(|map| {
                matches!(event, Event::Key(key) if
                    (key.modifiers.is_empty() && key.code == KeyCode::Enter && matches!(map.state.selection(), Some(crate::map::TileId::Group(_))))
                    || (map.state.group().is_some() && matches!(map.input.map_history_action(key), Some(Action::Parent | Action::HistoryBack))))
            });
            if plain_map
                && !group_action
                && let (Some(workspace), Some(map), Event::Key(key)) =
                    (&mut workspace, &app, &event)
                && ((key.code == KeyCode::Enter && key.modifiers.is_empty())
                    || matches!(
                        map.input.map_history_action(*key),
                        Some(Action::Parent | Action::HistoryBack)
                    ))
                && workspace.gap_barrier.is_none()
                && !workspace.page_loading
                && let Some(revision) = map.revision
            {
                let directory = if matches!(
                    map.input.map_history_action(*key),
                    Some(Action::Parent | Action::HistoryBack)
                ) {
                    map.snapshot
                        .entry(map.state.root())
                        .and_then(|entry| entry.parent)
                } else {
                    map.active_entry()
                        .filter(|entry| entry.kind == crate::snapshot::EntryKind::Directory)
                        .map(|entry| entry.id)
                };
                if let (Some(directory), Some(feed)) = (directory, &workspace.paged) {
                    let request = crate::api::DirectoryRequest {
                        root: map.snapshot.root().path.clone(),
                        directory: Some(directory),
                        after: None,
                        before: None,
                        limit: 256,
                        watermark: None,
                    };
                    feed.navigate(request.clone());
                    workspace.pending_page = Some(request);
                    workspace.page_transition = Some(PageTransition::ReadOnlyBrowse {
                        directory,
                        source: map.snapshot.root().path.clone(),
                        from: map.state.root(),
                        revision,
                    });
                    workspace.page_loading = true;
                    workspace.file_message = Some("Loading read-only directory...".into());
                    dirty = true;
                }
                continue;
            }
            if plain_map
                && matches!(event, Event::Key(key) if key.code == KeyCode::Char(' ') && key.modifiers.is_empty())
                && let (Some(workspace), Some(map)) = (&mut workspace, &app)
            {
                let selected = map.active_entry().map(|entry| entry.path.clone());
                if let Some(path) = selected.filter(|path| {
                    workspace.selection.filesystem().iter().any(|mark| {
                        mark.path() == path && mark.source_root() == map.snapshot.root().path
                    })
                }) {
                    workspace
                        .selection
                        .unflag(&crate::cleanup::CleanupTarget::Filesystem(path.clone()));
                    workspace.mark_evidence.remove(&path);
                    workspace.quarantined_marks.remove(&path);
                    if workspace.selection.filesystem().is_empty() {
                        workspace.quarantine_all_marks = false;
                    }
                    workspace.flags_changed = true;
                    workspace.file_message = Some("Removed the selected mark".into());
                } else {
                    workspace.file_message =
                        Some("Only existing visible marks can be removed in this view".into());
                }
                dirty = true;
                continue;
            }
            let closable = config_open || workspace_modal || map_modal;
            let viewport_event = plain_map
                && matches!(event, Event::Key(key)
                if (!key.modifiers.intersects(crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT)
                    && matches!(key.code, KeyCode::Char('+' | '-' | '=')))
                    || (key.modifiers == crossterm::event::KeyModifiers::SHIFT
                        && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)));
            let vim_move = plain_map
                && app.as_ref().is_some_and(|map| map.input.vim())
                && matches!(event, Event::Key(key) if key.modifiers.is_empty()
                    && matches!(key.code, KeyCode::Char('h' | 'j' | 'k' | 'l')));
            let safe = group_action
                || viewport_event
                || vim_move
                || matches!(
                    event,
                    Event::Resize(..) | Event::FocusGained | Event::FocusLost
                )
                || (plain_map
                    && matches!(event, Event::Key(key) if key.code == KeyCode::Char('c') && key.modifiers == crossterm::event::KeyModifiers::CONTROL))
                || matches!(event, Event::Key(key) if key.modifiers.is_empty()
                    && ((key.code == KeyCode::Esc && closable)
                        || (key.code == KeyCode::Char('?') && !config_open && !workspace_modal
                            && app.as_ref().is_some_and(|map| map.help.is_open()))
                        || (plain_map && matches!(key.code, KeyCode::Char('?' | 'q')
                            | KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down))));
            if !safe {
                continue;
            }
        }
        if let Event::Resize(width, height) = event {
            metrics::viewport(width, height);
            area = Rect::new(0, 0, width, height);
            aspect = cell_aspect(width, height);
            body = if endpoint.is_some() {
                live_layout(area, live_state.problem.is_some() && app.is_some())
            } else {
                area
            };
        }
        if let Some(workspace) = &mut workspace
            && workspace.popup.is_some()
        {
            if let Event::Key(key) = event {
                use crossterm::event::{KeyCode, KeyEventKind};
                if key.kind != KeyEventKind::Release
                    && matches!(key.code, KeyCode::Esc | KeyCode::Enter)
                {
                    workspace.popup = None;
                    let pending = workspace.pending_review.take();
                    if key.code == KeyCode::Enter {
                        if let Some(mode) = pending {
                            workspace.open_review_inner(app.as_mut(), vim, mode)?;
                        } else if workspace.pending_config_delete
                            && let Some(view) = &mut config_view
                        {
                            view.begin_file_delete();
                        }
                    }
                    workspace.pending_config_delete = false;
                    dirty = true;
                }
            }
            continue;
        }
        if let Some(view) = config_view.as_mut().filter(|_| config_open) {
            match metrics::input(pane, kind, || view.event(event)) {
                Outcome::Quit => {
                    config_open = false;
                    if let Some(app) = &mut app {
                        app.reset_input();
                    }
                    dirty = true;
                }
                Outcome::Redraw => metrics::invalidate(&mut dirty, pane),
                Outcome::ConfigDeleteFile => {
                    if let Some(workspace) = &mut workspace {
                        if options.read_only {
                            workspace.popup = Some(super::popup_box::PopupBox {
                                title: "Deletion disabled",
                                message: "Cannot delete files or directories while --read-only is enabled.\n\nPress Esc or Enter to close.",
                                warning: false,
                            });
                        } else if view
                            .delete_target()
                            .is_some_and(super::protected_paths::protected)
                        {
                            workspace.popup = Some(super::popup_box::PopupBox {
                                title: "System or package files",
                                message: "This selection may contain operating system or package-managed files. Deleting them can damage your system.\n\nEnter: open confirmation (no deletion yet)    Esc: cancel",
                                warning: true,
                            });
                            workspace.pending_config_delete = true;
                        } else {
                            view.begin_file_delete();
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
            vim = view.vim();
            waiting_input.set_vim(vim);
            if let Some(app) = &mut app {
                app.set_vim(vim);
            }
            if let Some(search) = workspace
                .as_mut()
                .and_then(|workspace| workspace.search.as_mut())
            {
                search.set_vim(vim);
            }
            continue;
        }
        if let Some(workspace) = &mut workspace
            && let Some(capture) = &mut workspace.multi_capture
        {
            match capture.event(&event) {
                CaptureEvent::Redraw => dirty = true,
                CaptureEvent::Wait => {}
                CaptureEvent::Cancel => {
                    if let Some(generation) = capture.types_generation
                        && let Some(worker) = &mut workspace.type_worker
                    {
                        worker.cancel_indexed_capture(generation);
                    }
                    workspace.multi_capture = None;
                    dirty = true;
                }
            }
            continue;
        }
        if let Some(workspace) = &mut workspace
            && let Some(capture) = &mut workspace.indexed_capture
        {
            match capture.event(&event) {
                CaptureEvent::Redraw => dirty = true,
                CaptureEvent::Wait => {}
                CaptureEvent::Cancel => {
                    if let Some(worker) = &mut workspace.type_worker {
                        worker.cancel_indexed_capture(capture.generation);
                    }
                    workspace.indexed_capture = None;
                    dirty = true;
                }
            }
            continue;
        }
        if let Some(workspace) = &mut workspace {
            dirty |= invalidate_unready_multi_modal(workspace, app.as_ref());
        }
        if let Some(workspace) = &mut workspace
            && let Some(modal) = &mut workspace.indexed_review
        {
            if modal
                .help
                .event(&mut modal.input, &event, modal.host.context())
                .is_some()
            {
                dirty = true;
            } else {
                match modal.host.event(&mut modal.input, &event) {
                    super::cleanup_review::IndexedReviewHostEvent::Closed => {
                        workspace.indexed_review = None;
                        dirty = true;
                    }
                    super::cleanup_review::IndexedReviewHostEvent::Redraw
                    | super::cleanup_review::IndexedReviewHostEvent::Help => dirty = true,
                    _ => {}
                }
            }
            continue;
        }
        if let Some(workspace) = &mut workspace
            && let Some(review) = &mut workspace.review
        {
            let outcome = metrics::input(pane, kind, || review.event(&event))?;
            if outcome == Outcome::Quit {
                workspace.review = None;
            }
            if outcome != Outcome::Wait {
                metrics::invalidate(&mut dirty, pane);
            }
            continue;
        }
        if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.volume_open) {
            let outcome = metrics::input(pane, kind, || {
                if let Some(volume) = &mut workspace.volume {
                    volume.event(&event)
                } else if let Event::Key(key) = event {
                    if matches!(
                        waiting_input.resolve(key, Context::Volumes),
                        Some(Action::Quit | Action::Escape)
                    ) {
                        Outcome::Quit
                    } else {
                        Outcome::Wait
                    }
                } else {
                    Outcome::Redraw
                }
            });
            if outcome == Outcome::Quit {
                if app.is_none() {
                    return Ok(());
                }
                workspace.volume_open = false;
            }
            if outcome != Outcome::Wait {
                metrics::invalidate(&mut dirty, pane);
            }
            continue;
        }
        if let Some(workspace) = workspace
            .as_mut()
            .filter(|workspace| workspace.candidates_open)
        {
            let outcome = if let Some(candidates) = &mut workspace.remote_candidates {
                metrics::input(pane, kind, || {
                    candidates.event(&event, &mut workspace.selection)
                })?
            } else if let Some(candidates) = &mut workspace.candidates {
                metrics::input(pane, kind, || {
                    candidates.event(&event, &mut workspace.selection)
                })?
            } else {
                Outcome::Wait
            };
            workspace.flags_changed |= outcome == Outcome::Flag;
            match outcome {
                Outcome::Quit => {
                    workspace.candidates_open = false;
                    if let Some(map) = &mut app {
                        map.reset_input();
                    }
                }
                Outcome::Review => {
                    workspace.open_review(app.as_mut(), vim, None, options.read_only)?
                }
                Outcome::Volumes => workspace.open_volumes(options.glyphs)?,
                _ => {}
            }
            if outcome != Outcome::Wait {
                metrics::invalidate(&mut dirty, pane);
            }
            continue;
        }
        if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.search_open) {
            if let Some(search) = &mut workspace.search {
                match metrics::input(pane, kind, || search.event(&event)) {
                    Outcome::Quit => {
                        if let Some(app) = &mut app {
                            workspace.search_open = false;
                            search.reset_input();
                            app.reset_input();
                        } else {
                            return Ok(());
                        }
                    }
                    Outcome::Flag => search.flag_selected(),
                    Outcome::Review => {
                        workspace.open_review(app.as_mut(), vim, None, options.read_only)?
                    }
                    _ => {}
                }
            }
            dirty = true;
            continue;
        }
        if matches!(event, Event::Key(_))
            && let Some(workspace) = &mut workspace
            && !workspace.page_loading
        {
            dirty |= workspace.file_message.take().is_some();
        }
        if let (Some(workspace), Some(map), Event::Key(key)) = (&mut workspace, &app, &event)
            && workspace.paged.is_some()
            && workspace.gap_barrier.is_none()
            && !workspace.page_loading
            && matches!(map.context(), Context::Map | Context::Entries)
            && !map.help.is_open()
            && let Some(action) = map.input.root_action(map.context(), *key)
            && workspace.source_roots.len() > 1
            && let Some(index) = workspace
                .source_roots
                .iter()
                .position(|root| *root == map.snapshot.root().path)
        {
            let count = workspace.source_roots.len();
            let next = if action == Action::NextRoot {
                (index + 1) % count
            } else {
                (index + count - 1) % count
            };
            let root = workspace.source_roots[next].clone();
            start_saved_source(workspace, root, interval)?;
            dirty = true;
            continue;
        }
        if let (Some(workspace), Some(map), Event::Key(key)) = (&mut workspace, &app, &event)
            && workspace.paged.is_some()
            && workspace.gap_barrier.is_none()
            && map.context() == Context::Map
            && !map.help.is_open()
            && !workspace.page_loading
            && let Some(frame) = &workspace.displayed_page
        {
            let direction = match map.input.map_history_action(*key) {
                Some(Action::Parent | Action::HistoryBack) => Some(super::HistoryDirection::Back),
                Some(Action::HistoryForward) => Some(super::HistoryDirection::Forward),
                _ => None,
            };
            if let Some(direction) = direction
                && let Ok(target) = workspace
                    .page_history
                    .target(direction, frame.page.watermark)
            {
                let request = crate::api::DirectoryRequest {
                    root: frame.snapshot.root().path.clone(),
                    directory: Some(target.directory),
                    after: target.cursor.after,
                    before: target.cursor.before,
                    limit: 256,
                    watermark: None,
                };
                workspace.paged.as_ref().unwrap().navigate(request.clone());
                workspace.pending_page = Some(request);
                workspace.page_transition = Some(PageTransition::Restore { direction, target });
                workspace.page_loading = true;
                workspace.file_message = Some("Loading indexed directory…".into());
                dirty = true;
                continue;
            }
            let (after, before) = match map.input.map_page_action(*key) {
                Some(Action::PageDown) => (frame.page.next, None),
                Some(Action::PageUp) => (None, frame.page.previous),
                _ => (None, None),
            };
            if after.is_some() || before.is_some() {
                let request = crate::api::DirectoryRequest {
                    root: frame.snapshot.root().path.clone(),
                    directory: Some(frame.page.directory.entry.id),
                    after,
                    before,
                    limit: 256,
                    watermark: None,
                };
                workspace.paged.as_ref().unwrap().navigate(request.clone());
                workspace.pending_page = Some(request);
                workspace.page_transition = Some(PageTransition::Install {
                    directory: frame.page.directory.entry.id,
                    revision: frame.page.watermark,
                    promote: false,
                });
                workspace.page_loading = true;
                workspace.file_message = Some("Loading indexed directory…".into());
                dirty = true;
                continue;
            }
        }
        if let (Some(workspace), Event::Key(key)) = (&mut workspace, &event)
            && workspace.source_jump.is_some()
            && key.code == crossterm::event::KeyCode::Esc
            && !app.as_ref().is_some_and(|map| map.help.is_open())
        {
            cancel_source_jump(workspace);
            workspace.page_loading = false;
            workspace.file_message = Some("Source switch cancelled".into());
            dirty = true;
            continue;
        }
        if page_input_blocked(workspace.as_ref(), app.as_ref(), &event) {
            continue;
        }
        let previous_state = if workspace
            .as_ref()
            .is_some_and(|workspace| workspace.paged.is_some())
        {
            app.as_ref().map(|map| map.state.clone())
        } else {
            None
        };
        let previous_type_marks = app.as_ref().and_then(|map| {
            let panel = map.types.as_ref()?;
            Some((
                panel.mark_generation(),
                panel.index().scope().clone(),
                panel
                    .marked_keys()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>(),
            ))
        });
        let outcome = metrics::input(pane, kind, || {
            Ok::<_, FrameError>(if let Some(app) = &mut app {
                app.event(event, body, aspect)?
            } else if let Some(outcome) =
                waiting_help.event(&mut waiting_input, &event, Context::Map)
            {
                outcome
            } else if let Event::Key(key) = event {
                match waiting_input.resolve(key, Context::Map) {
                    Some(Action::Quit | Action::Escape) => Outcome::Quit,
                    Some(Action::Config) => Outcome::Config,
                    _ => Outcome::Wait,
                }
            } else {
                Outcome::Redraw
            })
        })?;
        if let (Some(workspace), Some(before), Some(map)) =
            (&mut workspace, previous_state.as_ref(), app.as_ref())
            && (before.selection() != map.state.selection()
                || before.root() != map.state.root()
                || before.group() != map.state.group())
        {
            workspace.invalidated_group_selection = None;
        }
        if let (Some(workspace), Some(map), Some((generation, scope, before))) =
            (&mut workspace, &mut app, previous_type_marks)
            && let Some(panel) = map.types.as_ref()
            && panel.mark_generation() != generation
            && panel.index().scope() == &scope
        {
            let after: std::collections::BTreeSet<_> = panel.marked_keys().cloned().collect();
            // Keep the same published view locked through baseline capture: a
            // later view must not silently authenticate this input event.
            let view = workspace.paged.as_ref().map(|feed| feed.view.borrow());
            let frame =
                workspace.displayed_page.as_ref().filter(|frame| {
                    map.revision == Some(frame.page.watermark)
                        && scope.revision == map.revision
                        && frame.snapshot.root().path == scope.source
                        && frame.snapshot.root().object == scope.source_object
                        && frame.snapshot.entry(scope.root).is_some_and(|browse| {
                            browse.path == scope.browse_path && browse.object == scope.browse_object
                        })
                        && workspace.paged.as_ref().zip(view.as_ref()).is_some_and(
                            |(feed, view)| {
                                multi_feed_ready(feed, view, frame.page.watermark, frame)
                            },
                        )
                });
            #[cfg(test)]
            let frame = frame.filter(|_| !workspace.test_block_type_mark.load(Ordering::Acquire));
            let result = if workspace.paged.is_some() {
                workspace.type_marks.update_verified(
                    &scope.source,
                    &scope.browse_path,
                    &before,
                    &after,
                    frame,
                    scope.root,
                )
            } else {
                workspace.type_marks.update(
                    &scope.source,
                    &scope.browse_path,
                    &before,
                    &after,
                    frame,
                    scope.root,
                )
            };
            drop(view);
            if let Err(error) = result {
                if let Some(panel) = map.types.as_mut() {
                    panel.restore_marked_keys(&before);
                }
                workspace.file_message = Some(format!("Cannot mark file type: {error}"));
            } else if before != after {
                workspace.summary_job = None;
                workspace.summary_failed = None;
                workspace.summary_retry_at = None;
                map.pending_remote_selection(&workspace.selection, workspace.type_marks.len());
                dirty = true;
            }
        }
        if let (Some(workspace), Some(map)) = (&mut workspace, &mut app)
            && let Some(feed) = &workspace.paged
            && let Some(previous) = previous_state
            && previous.root() != map.state.root()
        {
            let directory = map.state.root();
            let promote = previous.browse_root() != map.state.browse_root();
            let revision = map.revision;
            map.restore_pending_state(previous);
            let request = crate::api::DirectoryRequest {
                root: map.snapshot.root().path.clone(),
                directory: Some(directory),
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            };
            feed.navigate(request.clone());
            workspace.pending_page = Some(request);
            if let Some(revision) = revision {
                workspace.page_transition = Some(PageTransition::Install {
                    directory,
                    revision,
                    promote,
                });
            }
            workspace.page_loading = true;
            workspace.file_message = Some("Loading indexed directory…".into());
            dirty = true;
        }
        match outcome {
            Outcome::Wait => {}
            Outcome::Config => {
                if let Some((settings, scope, palette)) = &configuration {
                    config_view.get_or_insert_with(|| {
                        let mut view =
                            ConfigView::new(settings.clone(), scope.clone(), vim, *palette);
                        view.intercept_file_delete();
                        view
                    });
                    config_open = true;
                    if let Some(app) = &mut app {
                        app.reset_input();
                    }
                    dirty = true;
                }
            }
            Outcome::Redraw => metrics::invalidate(&mut dirty, pane),
            Outcome::Candidates => {
                if let Some(workspace) = &mut workspace {
                    workspace.file_message = None;
                    if workspace.paged.is_some() {
                        if let Some(candidates) = &mut workspace.remote_candidates {
                            candidates.retry_if_unavailable();
                            workspace.candidates_open = true;
                        } else if let (Some(client), Some(map), Some(revision)) = (
                            &workspace.client,
                            &app,
                            app.as_ref().and_then(|map| map.revision),
                        ) && let Some(browse) =
                            map.snapshot.entry(map.state.browse_root())
                        {
                            match RemoteCandidates::new(
                                client.clone(),
                                map.snapshot.root(),
                                browse,
                                revision,
                                vim,
                            ) {
                                Ok(candidates) => {
                                    workspace.remote_candidates = Some(candidates);
                                    workspace.candidates_open = true;
                                }
                                Err(error) => {
                                    workspace.file_message =
                                        Some(format!("Indexed candidates unavailable: {error}"))
                                }
                            }
                        }
                    } else {
                        workspace
                            .candidates
                            .get_or_insert_with(|| Candidates::new(vim));
                        workspace.candidates_open = true;
                    }
                    if let Some(map) = &mut app {
                        map.reset_input();
                    }
                    dirty = true;
                }
            }
            Outcome::Flag => {
                if let (Some(workspace), Some(map)) = (&mut workspace, &app)
                    && let Some(entry) = map.active_entry()
                {
                    if map.remote_tree.is_some() && map.panels.focus() == super::panels::Pane::Tree
                    {
                        if let Some(mark) = FilesystemMark::from_indexed(
                            map.snapshot.root(),
                            entry,
                            vec!["Selected path".into()],
                        ) {
                            toggle_mark(&mut workspace.selection, mark);
                        }
                    } else {
                        toggle_path(
                            &mut workspace.selection,
                            &map.snapshot,
                            entry.id,
                            vec!["Selected path".into()],
                        );
                    }
                    workspace.flags_changed = true;
                    #[cfg(test)]
                    if let Some((started, release)) = &workspace.after_flag {
                        let _ = started.send(());
                        let _ = release.recv();
                    }
                    dirty = true;
                }
            }
            Outcome::ClearUnresolvedTypeMarks => {
                if let (Some(workspace), Some(map)) = (&mut workspace, &mut app) {
                    let discarded = map.type_recovery.unresolved_keys();
                    let live = map
                        .types
                        .as_ref()
                        .into_iter()
                        .flat_map(super::types::TypePanel::marked_scopes)
                        .map(|(source, browse, key)| {
                            (source.to_owned(), browse.to_owned(), key.clone())
                        })
                        .collect();
                    match workspace.type_marks.discard_recovered(&discarded, &live) {
                        Ok(()) => {
                            map.type_recovery.clear_unresolved(map.types.as_mut());
                            workspace.summary_job = None;
                            workspace.summary_failed = None;
                            workspace.summary_retry_at = None;
                            map.pending_remote_selection(
                                &workspace.selection,
                                workspace.type_marks.len(),
                            );
                            workspace.file_message = Some(format!(
                                "Cleared {} unresolved file-type marks",
                                discarded.len()
                            ));
                        }
                        Err(error) => {
                            workspace.file_message = Some(format!(
                                "Could not clear unresolved file-type marks: {error}"
                            ))
                        }
                    }
                    dirty = true;
                }
            }
            Outcome::OpenNative => {
                if let (Some(workspace), Some(map)) = (&mut workspace, &app) {
                    #[cfg(test)]
                    {
                        workspace.native_action_attempts += 1;
                        if workspace.native_dry_run {
                            workspace.native_authorized_attempts +=
                                usize::from(workspace.verified_native_root(&map.snapshot));
                            continue;
                        }
                    }
                    workspace.open_native(map)?;
                    dirty = true;
                }
            }
            Outcome::EditSelectedFile => {
                if let (Some(workspace), Some(map)) = (&mut workspace, &mut app) {
                    #[cfg(test)]
                    {
                        workspace.native_action_attempts += 1;
                        if workspace.native_dry_run {
                            workspace.native_authorized_attempts +=
                                usize::from(workspace.verified_native_root(&map.snapshot));
                            continue;
                        }
                    }
                    if !workspace.verified_native_root(&map.snapshot)
                        || workspace.file_target(map).is_none()
                    {
                        // No editor will run, so keep the existing input reader.
                        workspace.edit(map, session, options.mouse)?;
                        dirty = true;
                        continue;
                    }
                    reader.as_mut().expect("reader active").before_handoff()?;
                    workspace.edit(map, session, options.mouse)?;
                    terminal.clear()?;
                    map.reset_input();
                    let size = terminal.size()?;
                    area = Rect::new(0, 0, size.width, size.height);
                    aspect = cell_aspect(area.width, area.height);
                    dirty = true;
                }
            }
            Outcome::Review | Outcome::ReviewPermanent => {
                if let Some(workspace) = &mut workspace {
                    let mode = if outcome == Outcome::ReviewPermanent {
                        CleanupMode::Permanent
                    } else {
                        CleanupMode::Trash
                    };
                    workspace.open_review(app.as_mut(), vim, Some(mode), options.read_only)?;
                    dirty = true;
                }
            }
            Outcome::Volumes => {
                if let Some(workspace) = &mut workspace {
                    if let Some(map) = &mut app {
                        map.reset_input();
                    }
                    workspace.open_volumes(options.glyphs)?;
                    dirty = true;
                }
            }
            Outcome::Search | Outcome::Quit
                if workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.starts_in_search)
                    || outcome == Outcome::Search =>
            {
                if let Some(workspace) = &mut workspace {
                    if let (Some(client), Some(map)) = (&workspace.client, &app)
                        && let Some(scope) = map
                            .snapshot
                            .entry(map.state.browse_root())
                            .map(|entry| &entry.path)
                        && (workspace.search.is_none()
                            || workspace.paged.is_some()
                                && workspace.search_revision != map.revision
                            || !workspace.starts_in_search
                                && workspace.search.as_ref().and_then(SearchPane::scope)
                                    != Some(scope.as_path()))
                    {
                        let query = Query {
                            view: View::Search,
                            text: Default::default(),
                            scope: Some(scope.clone()),
                            metric: map.options.metric,
                            filters: Default::default(),
                        };
                        let backend: Box<dyn query::Backend> = if workspace.paged.is_some() {
                            Box::new(paged_live::PagedSearchBackend::new(
                                client.clone(),
                                map.snapshot.root(),
                                map.snapshot
                                    .entry(map.state.browse_root())
                                    .expect("browse scope checked"),
                                map.revision
                                    .ok_or("indexed search requires a displayed revision")?,
                            )?)
                        } else {
                            Box::new(query::Managed::new(client.clone())?)
                        };
                        workspace.search = Some(SearchPane::open(
                            backend,
                            query,
                            String::new(),
                            50,
                            vim,
                            true,
                        )?);
                        workspace.search_revision = map.revision;
                        workspace.flags_changed = true;
                    }
                    workspace.search_open = workspace.search.is_some();
                    if let Some(app) = &mut app {
                        app.reset_input();
                    }
                    dirty = true;
                }
            }
            Outcome::Quit => return Ok(()),
            _ => {}
        }
        requested |= dirty;
        if let (Some(workspace), Some(map)) = (&mut workspace, &app) {
            retry_blocked_refresh(workspace, map);
        }
    }
}

fn draw_candidate_message(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    glyphs: super::Glyphs,
    message: Option<&str>,
    help_open: bool,
) {
    if let Some(message) = message
        && area.height > 2
        && !help_open
    {
        let row = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        frame.render_widget(ratatui::widgets::Clear, row);
        frame.render_widget(
            Paragraph::new(crate::map::escape_label(message.as_ref(), glyphs)),
            row,
        );
    }
}

/// Never show a page from a previously displayed directory after navigation.
fn preview_matches_displayed_directory<R>(map: &MapApp<'_, R>, preview: &Snapshot) -> bool {
    map.snapshot.entry(map.state.root()).is_some_and(|entry| {
        dunce::simplified(&entry.path) == dunce::simplified(&preview.root().path)
    })
}

/// Keep the interactive committed map visible while showing provisional data.
fn draw_paged_preview<R: FrameSource>(
    frame: &mut ratatui::Frame<'_>,
    committed_app: &mut MapApp<'_, R>,
    preview_app: &mut MapApp<'_, TerminalMapSource>,
    committed: Rect,
    label: Rect,
    preview: Rect,
    aspect: f64,
) -> io::Result<()> {
    committed_app
        .draw_in(frame, committed, aspect)
        .map_err(io::Error::other)?;
    let label_text = if preview_app
        .snapshot
        .issues()
        .iter()
        .any(|issue| issue.message == super::local_scan::PREVIEW_PAGE_LIMIT_MESSAGE)
    {
        "Scanning preview: partial directory (read-only)"
    } else {
        "Scanning preview (read-only)"
    };
    frame.render_widget(Paragraph::new(label_text), label);
    preview_app
        .draw_in(frame, preview, aspect)
        .map_err(io::Error::other)?;
    // Input always belongs to the committed pane. Do not display shortcuts
    // in the read-only preview that suggest it can receive keyboard input.
    if preview.height > 8 {
        let footer = Rect::new(preview.x, preview.bottom() - 2, preview.width, 2);
        frame.render_widget(ratatui::widgets::Clear, footer);
    }
    Ok(())
}

fn paged_preview_layout(area: Rect) -> Option<(Rect, Rect, Rect)> {
    if area.width >= 80 && area.height >= 4 {
        let width = area.width / 2;
        let committed = Rect::new(area.x, area.y, width, area.height);
        let label = Rect::new(area.x.saturating_add(width), area.y, area.width - width, 1);
        let preview = Rect::new(
            label.x,
            area.y.saturating_add(1),
            label.width,
            area.height - 1,
        );
        Some((committed, label, preview))
    } else if area.width > 0 && area.height >= 6 {
        let height = area.height / 2;
        let committed = Rect::new(area.x, area.y, area.width, height);
        let label = Rect::new(area.x, area.y.saturating_add(height), area.width, 1);
        let preview = Rect::new(
            area.x,
            label.y.saturating_add(1),
            area.width,
            area.height - height - 1,
        );
        Some((committed, label, preview))
    } else {
        None
    }
}

fn live_layout(area: Rect, cached_disconnect: bool) -> Rect {
    let status = area.height.min(if cached_disconnect { 2 } else { 1 });
    Rect::new(
        area.x,
        area.y.saturating_add(status),
        area.width,
        area.height - status,
    )
}

fn frame_interval(fps: NonZeroU16) -> Duration {
    Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(fps.get())))
}

pub(super) fn cell_aspect(columns: u16, rows: u16) -> f64 {
    terminal::window_size()
        .ok()
        .filter(|size| {
            size.columns == columns
                && size.rows == rows
                && columns > 0
                && rows > 0
                && size.width >= columns
                && size.height >= rows
        })
        .map(|size| {
            (f64::from(size.height) / f64::from(rows))
                / (f64::from(size.width) / f64::from(columns))
        })
        .filter(|ratio| (0.5..=4.0).contains(ratio))
        .unwrap_or(2.0)
}

#[derive(Default)]
struct Session {
    automatic: bool,
    #[cfg(not(windows))]
    raw: bool,
    #[cfg(windows)]
    console: Option<super::console_modes::ConsoleModes>,
    screen: bool,
    mouse: bool,
    #[cfg(unix)]
    paste: bool,
    #[cfg(unix)]
    keyboard_active: bool,
    #[cfg(unix)]
    focus: bool,
}

impl Session {
    fn enter(&mut self, mouse: bool) -> io::Result<()> {
        #[cfg(windows)]
        if let Some(console) = &self.console {
            console.restore()?;
        }
        terminal::enable_raw_mode()?;
        #[cfg(not(windows))]
        {
            self.raw = true;
        }
        self.screen = true;
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        #[cfg(unix)]
        {
            self.paste = true;
            execute!(io::stdout(), EnableBracketedPaste)?;
            if self.automatic {
                self.focus = true;
                execute!(io::stdout(), EnableFocusChange)?;
            }
            self.keyboard_active = true;
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        if mouse {
            self.mouse = true;
            execute!(io::stdout(), EnableMouseCapture)?;
        }
        Ok(())
    }

    fn restore(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        if std::mem::take(&mut self.mouse) {
            result = result.and(execute!(io::stdout(), DisableMouseCapture));
        }
        #[cfg(unix)]
        if std::mem::take(&mut self.focus) {
            result = result.and(execute!(io::stdout(), DisableFocusChange));
        }
        #[cfg(unix)]
        if std::mem::take(&mut self.keyboard_active) {
            result = result.and(execute!(io::stdout(), PopKeyboardEnhancementFlags));
        }
        #[cfg(unix)]
        if std::mem::take(&mut self.paste) {
            result = result.and(execute!(io::stdout(), DisableBracketedPaste));
        }
        if std::mem::take(&mut self.screen) {
            result = result.and(execute!(io::stdout(), LeaveAlternateScreen));
            result = result.and(execute!(io::stdout(), Show));
        }
        #[cfg(not(windows))]
        if std::mem::take(&mut self.raw) {
            result = result.and(terminal::disable_raw_mode());
        }
        #[cfg(windows)]
        if let Some(console) = &self.console {
            result = result.and(console.restore());
        }
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod theme_sync_tests {
    use super::*;
    use crate::{
        appearance::Appearance,
        palette::{ColorChoice, ColorDepth, Theme as PaletteTheme},
        tui::Theme,
    };

    #[test]
    fn startup_appearance_syncs_light_and_monochrome_options_theme() {
        let light_palette = TerminalPalette {
            theme: PaletteTheme::Light,
            depth: ColorDepth::TrueColor,
        };
        let mut options = Options::default();
        let mut renderer = TerminalMapSource::new(light_palette);
        let mut palette = light_palette;
        startup_appearance(
            &mut options,
            &mut renderer,
            &mut palette,
            Appearance {
                theme: Some(PaletteTheme::Light),
                color: ColorChoice::Always,
            },
        );
        assert_eq!(options.theme, Theme::Light);
        assert_eq!(renderer.palette(), Some(light_palette));

        let mut mono_options = Options {
            theme: Theme::Monochrome,
            ..Options::default()
        };
        sync_options_theme(&mut mono_options, light_palette);
        assert_eq!(mono_options.theme, Theme::Monochrome);

        let mut default_with_mono_palette = Options::default();
        sync_options_theme(
            &mut default_with_mono_palette,
            TerminalPalette {
                theme: PaletteTheme::Light,
                depth: ColorDepth::Monochrome,
            },
        );
        assert_eq!(default_with_mono_palette.theme, Theme::Monochrome);
    }
}
