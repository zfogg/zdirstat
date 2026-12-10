use std::{
    collections::HashSet,
    io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Arc,
};

use crossterm::event::Event;
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    widgets::{Paragraph, Wrap},
};

use crate::{
    api::Client,
    candidates::{Report, Rules},
    cleanup::{
        CleanupMode, CleanupOutcome, CleanupPlan, CleanupResults, CleanupSelection, CleanupTarget,
        FilesystemMark,
    },
    docker::{DockerEngine, DockerInventory, DockerObject},
    index::Revision,
    map::{Glyphs, StyleRole, escape_label},
    operation_metrics::{Count, InFlight, Size},
    palette::TerminalPalette,
    query,
    scan::NativeSnapshotProvider,
    snapshot::{Bytes, EntryId, Snapshot},
    telemetry::{self, Context as TraceContext, KeyValue, Outcome as TraceOutcome, Severity},
};

use super::{
    Direction, Outcome,
    cleanup_job::CleanupJob as Job,
    input::{Action, Context, Input, KeyboardShortcutTextColorized, ShortcutHelp},
    widgets::path_header,
};

static REVIEW_TARGETS: Size = Size::new("zdirstat.tui.review.targets", "{target}");
static REVIEW_ACTIVE: InFlight = InFlight::new("zdirstat.tui.review.jobs.active", "{job}");
static REVIEW_ACTIONS: Count = Count::new("zdirstat.tui.review.actions", "{action}");

fn review_action(action: &'static str) {
    if telemetry::enabled() {
        REVIEW_ACTIONS.add(1, &[KeyValue::new("review.action", action)]);
    }
}

pub(super) fn toggle_path(
    selection: &mut CleanupSelection,
    snapshot: &Snapshot,
    id: EntryId,
    reasons: Vec<String>,
) {
    let Some(mark) = FilesystemMark::from_snapshot(snapshot, id, reasons) else {
        return;
    };
    toggle_mark(selection, mark);
}

pub(super) fn toggle_mark(selection: &mut CleanupSelection, mark: FilesystemMark) {
    if selection
        .filesystem()
        .iter()
        .any(|selected| selected.path() == mark.path())
    {
        selection.unflag(&CleanupTarget::Filesystem(mark.path().into()));
    } else {
        selection.flag_filesystem(mark);
    }
}

pub(super) fn flagged_ids(selection: &CleanupSelection, snapshot: &Snapshot) -> HashSet<EntryId> {
    if selection.filesystem().is_empty() {
        return HashSet::new();
    }
    let paths: std::collections::HashMap<_, _> = snapshot
        .entries()
        .map(|entry| (entry.path.as_path(), entry))
        .collect();
    selection
        .filesystem()
        .iter()
        .filter_map(|mark| {
            let entry = paths.get(mark.path())?;
            mark.matches_in(snapshot, entry).then_some(entry.id)
        })
        .collect()
}

type CandidateJob = Job<(Arc<Snapshot>, Report, Option<Revision>)>;

pub(super) struct Candidates {
    input: Input,
    help: ShortcutHelp,
    cursor: usize,
    page: usize,
    group: Option<EntryId>,
    rows: Vec<EntryId>,
    filesystem: Option<(Arc<Snapshot>, Report)>,
    filesystem_revision: Option<Revision>,
    flags: HashSet<EntryId>,
    reclaim: Option<Bytes>,
    pub(super) flags_dirty: bool,
    fs_job: Option<CandidateJob>,
    docker: Option<Result<DockerInventory, String>>,
    docker_job: Option<Job<Result<DockerInventory, String>>>,
    show_docker: bool,
}

/// Indexed Candidates are loaded in bounded windows while the host owns marks.
pub(super) struct RemoteCandidates {
    pane: super::candidates::CandidatePane,
    worker: super::candidates::CandidateWorker,
    scope: super::candidates::CandidateScope,
    input: Input,
    help: ShortcutHelp,
    docker: Candidates,
    show_docker: bool,
}

impl RemoteCandidates {
    pub fn help_open(&self) -> bool {
        if self.show_docker {
            self.docker.help.is_open()
        } else {
            self.help.is_open()
        }
    }
    pub fn new(
        client: Client,
        source: &crate::snapshot::Entry,
        browse: &crate::snapshot::Entry,
        revision: Revision,
        vim: bool,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let scope = super::candidates::CandidateScope::new(source, browse, revision)?;
        let mut worker = super::candidates::CandidateWorker::start(client)?;
        let mut pane = super::candidates::CandidatePane::default();
        let generation = worker.request_window(super::candidates::CandidateWindowRequest {
            scope: scope.clone(),
            rules: Default::default(),
            rank: super::candidates::CandidatePane::first_window(),
        });
        pane.begin(generation, &scope);
        let mut input = Input::new(vim);
        input.set_workspace_available(true, true);
        Ok(Self {
            pane,
            worker,
            scope,
            input,
            help: ShortcutHelp::default(),
            docker: Candidates::new(vim),
            show_docker: false,
        })
    }

    pub fn update(
        &mut self,
        source: &crate::snapshot::Entry,
        browse: &crate::snapshot::Entry,
        revision: Revision,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let next = super::candidates::CandidateScope::new(source, browse, revision)?;
        let mut changed = false;
        if !self.scope.matches(&next) {
            let refresh = self.pane.refresh_request(next.clone(), Default::default());
            self.scope = next;
            if let Some(refresh) = refresh {
                let generation = self.worker.request_refresh(refresh);
                self.pane.begin(generation, &self.scope);
            } else {
                self.request(super::candidates::CandidatePane::first_window());
            }
            changed = true;
        }
        if let Some(event) = self.worker.try_result() {
            changed |= self.pane.apply(event);
        }
        if self.worker.is_finished() {
            return Err(io::Error::other("candidate worker stopped").into());
        }
        if self.show_docker {
            changed |= self.docker.update(None, None)?;
        }
        Ok(changed)
    }

    fn request(&mut self, rank: crate::index::candidate_stage::CandidateRankSpec) {
        let generation = self
            .worker
            .request_window(super::candidates::CandidateWindowRequest {
                scope: self.scope.clone(),
                rules: Default::default(),
                rank,
            });
        self.pane.begin(generation, &self.scope);
    }

    pub fn retry_if_unavailable(&mut self) -> bool {
        if matches!(
            self.pane.state(),
            super::candidates::CandidatePaneState::Unavailable(_)
        ) {
            self.request(super::candidates::CandidatePane::first_window());
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(super) fn unavailable(&self) -> bool {
        matches!(
            self.pane.state(),
            super::candidates::CandidatePaneState::Unavailable(_)
        )
    }

    pub fn event(
        &mut self,
        event: &Event,
        selection: &mut CleanupSelection,
    ) -> io::Result<Outcome> {
        if self.show_docker {
            let outcome = self.docker.event(event, selection)?;
            self.show_docker = self.docker.show_docker;
            return Ok(outcome);
        }
        if let Some(outcome) = self.help.event(&mut self.input, event, Context::Cleanup) {
            return Ok(outcome);
        }
        let Event::Key(key) = event else {
            if matches!(event, Event::FocusLost | Event::Paste(_)) {
                self.input.clear();
            }
            return Ok(if matches!(event, Event::Resize(..)) {
                Outcome::Redraw
            } else {
                Outcome::Wait
            });
        };
        use super::candidates::CandidateNavigation as Nav;
        let navigation = match self.input.resolve(*key, Context::Cleanup) {
            Some(Action::Quit) => return Ok(Outcome::Quit),
            Some(Action::Escape) if !self.pane.in_group() => return Ok(Outcome::Quit),
            Some(Action::Escape) => Some(Nav::Back),
            Some(Action::Move(Direction::Up)) => Some(Nav::Up),
            Some(Action::Move(Direction::Down)) => Some(Nav::Down),
            Some(Action::PageUp) => Some(Nav::Previous),
            Some(Action::PageDown) => Some(Nav::Next),
            Some(Action::First) => Some(Nav::First),
            Some(Action::Last) => Some(Nav::Last),
            Some(Action::Activate) if self.retry_if_unavailable() => return Ok(Outcome::Redraw),
            Some(Action::Activate) => Some(Nav::OpenGroup),
            Some(Action::ToggleMark) => {
                if let Ok(Some(intent)) = self.pane.toggle_mark() {
                    toggle_mark(selection, intent.mark);
                    return Ok(Outcome::Flag);
                }
                return Ok(Outcome::Wait);
            }
            Some(Action::ReviewCleanup) => return Ok(Outcome::Review),
            Some(Action::OpenVolumes) => return Ok(Outcome::Volumes),
            Some(Action::SwitchCandidates) => {
                self.docker.show_docker = true;
                self.docker.open_docker()?;
                self.show_docker = true;
                return Ok(Outcome::Redraw);
            }
            _ => return Ok(Outcome::Wait),
        };
        if let Some(navigation) = navigation {
            if navigation == Nav::Back {
                if let Some(request) = self
                    .pane
                    .group_back_request(self.scope.clone(), Default::default())
                {
                    let generation = self.worker.request_refresh(request);
                    self.pane.begin(generation, &self.scope);
                    return Ok(Outcome::Redraw);
                }
                return Ok(Outcome::Wait);
            }
            if let Some(rank) = self.pane.navigate(navigation) {
                self.request(rank);
            }
            return Ok(Outcome::Redraw);
        }
        Ok(Outcome::Wait)
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: TerminalPalette,
        glyphs: Glyphs,
        selection: &CleanupSelection,
    ) {
        if self.show_docker {
            self.docker.draw(frame, area, palette, glyphs, selection);
            return;
        }
        self.pane
            .draw(frame, area, palette, glyphs, true, |scope, entry| {
                selection.filesystem().iter().any(|mark| {
                    mark.indexed_evidence(scope.source())
                        .is_some_and(|evidence| {
                            evidence.path == entry.path
                                && evidence.object == entry.object
                                && evidence.kind == entry.kind
                                && evidence.created == entry.created_at
                        })
                })
            });
        self.help.set_key_style(palette.shortcut_ratatui());
        self.help.draw(
            area,
            frame.buffer_mut(),
            palette.ratatui(StyleRole::Panel),
            &self.input,
            Context::Cleanup,
        );
    }
}

impl Candidates {
    pub fn help_open(&self) -> bool {
        self.help.is_open()
    }
    pub fn new(vim: bool) -> Self {
        let mut input = Input::new(vim);
        input.set_workspace_available(true, false);
        Self {
            input,
            help: ShortcutHelp::default(),
            cursor: 0,
            page: 1,
            group: None,
            rows: Vec::new(),
            filesystem: None,
            filesystem_revision: None,
            flags: HashSet::new(),
            reclaim: None,
            flags_dirty: true,
            fs_job: None,
            docker: None,
            docker_job: None,
            show_docker: false,
        }
    }

    pub fn update(
        &mut self,
        snapshot: Option<Arc<Snapshot>>,
        revision: Option<Revision>,
    ) -> io::Result<bool> {
        let filesystem = self.fs_job.as_ref().map(Job::poll).transpose()?.flatten();
        let docker = self
            .docker_job
            .as_ref()
            .map(Job::poll)
            .transpose()?
            .flatten();
        let changed = filesystem.is_some() || docker.is_some();
        if let Some((source, report, revision)) = filesystem {
            self.fs_job = None;
            let selected = self.rows.get(self.cursor).copied();
            self.filesystem = Some((source, report));
            self.filesystem_revision = revision;
            self.flags_dirty = true;
            self.rows(selected);
        }
        if let Some(result) = docker {
            self.docker_job = None;
            self.docker = Some(result);
        }
        if let Some(snapshot) = snapshot {
            if self
                .filesystem
                .as_ref()
                .is_some_and(|(source, _)| Arc::ptr_eq(source, &snapshot))
            {
                self.filesystem_revision = revision;
            } else if self.fs_job.is_none() {
                self.fs_job = Some(Job::start(move || {
                    let report = Report::from_snapshot(&snapshot, &Rules::default(), |_| None);
                    (snapshot, report, revision)
                })?);
            }
        }
        Ok(changed)
    }

    pub fn pending(&self) -> bool {
        self.fs_job.is_some() || self.docker_job.is_some()
    }

    pub fn update_flags(&mut self, selection: &CleanupSelection) {
        if let Some((snapshot, report)) = &self.filesystem {
            self.flags = flagged_ids(selection, snapshot);
            self.reclaim = report.estimate(
                self.flags
                    .iter()
                    .copied()
                    .filter(|id| report.candidate(*id).is_some()),
            );
            self.flags_dirty = false;
        }
    }

    pub fn invalidate_docker(&mut self) -> io::Result<()> {
        self.docker = None;
        if self.show_docker {
            self.open_docker()?;
        }
        Ok(())
    }

    fn rows(&mut self, selected: Option<EntryId>) {
        let Some((_, report)) = &self.filesystem else {
            return;
        };
        if self.group.is_some_and(|id| report.candidate(id).is_none()) {
            self.group = None;
        }
        self.rows = match self.group {
            Some(group) => report.members(group).iter().map(|row| row.id).collect(),
            None => report
                .candidates()
                .iter()
                .filter(|row| row.group.is_none())
                .map(|row| row.id)
                .collect(),
        };
        if !self.show_docker {
            self.cursor = selected
                .and_then(|id| self.rows.iter().position(|row| *row == id))
                .unwrap_or_else(|| self.cursor.min(self.rows.len().saturating_sub(1)));
        }
    }

    fn object(&self) -> Option<&DockerObject> {
        self.docker
            .as_ref()?
            .as_ref()
            .ok()?
            .objects
            .get(self.cursor)
    }

    fn open_docker(&mut self) -> io::Result<()> {
        if self.docker_job.is_none() {
            self.docker_job = Some(Job::start(|| {
                DockerEngine::default()
                    .inventory(None)
                    .map_err(|error| error.to_string())
            })?);
        }
        Ok(())
    }

    pub fn event(
        &mut self,
        event: &Event,
        selection: &mut CleanupSelection,
    ) -> io::Result<Outcome> {
        let context = Context::Cleanup;
        if let Some(outcome) = self.help.event(&mut self.input, event, context) {
            return Ok(outcome);
        }
        let Event::Key(key) = event else {
            if matches!(event, Event::FocusLost | Event::Paste(_)) {
                self.input.clear();
            }
            return Ok(if matches!(event, Event::Resize(..)) {
                Outcome::Redraw
            } else {
                Outcome::Wait
            });
        };
        let count = if self.show_docker {
            self.docker
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .map_or(0, |inventory| inventory.objects.len())
        } else {
            self.rows.len()
        };
        let last = count.saturating_sub(1);
        match self.input.resolve(*key, context) {
            Some(Action::Escape) if !self.show_docker && self.group.is_some() => {
                let selected = self.group.take();
                self.rows(selected);
            }
            Some(Action::Quit | Action::Escape) => {
                self.input.clear();
                return Ok(Outcome::Quit);
            }
            Some(Action::SwitchCandidates) => {
                self.show_docker = !self.show_docker;
                self.cursor = 0;
                if self.show_docker {
                    self.open_docker()?;
                }
            }
            Some(Action::Move(Direction::Up)) => self.cursor = self.cursor.saturating_sub(1),
            Some(Action::Move(Direction::Down)) => self.cursor = (self.cursor + 1).min(last),
            Some(Action::PageUp) => self.cursor = self.cursor.saturating_sub(self.page),
            Some(Action::PageDown) => self.cursor = (self.cursor + self.page).min(last),
            Some(Action::First) => self.cursor = 0,
            Some(Action::Last) => self.cursor = last,
            Some(Action::ReviewCleanup) => {
                self.input.clear();
                return Ok(Outcome::Review);
            }
            Some(Action::OpenVolumes) => {
                self.input.clear();
                return Ok(Outcome::Volumes);
            }
            Some(Action::ToggleMark) if self.show_docker => {
                if let Some(object) = self.object() {
                    let target = CleanupTarget::Docker(Box::new(object.object_ref.clone()));
                    if selection
                        .docker()
                        .iter()
                        .any(|old| old.object_ref == object.object_ref)
                    {
                        selection.unflag(&target);
                    } else if object.disposition.is_candidate() {
                        selection.flag_docker(object.clone());
                    }
                }
                return Ok(Outcome::Flag);
            }
            Some(Action::ToggleMark) => {
                if let Some((snapshot, report)) = &self.filesystem
                    && let Some(row) = self
                        .rows
                        .get(self.cursor)
                        .and_then(|id| report.candidate(*id))
                {
                    toggle_path(
                        selection,
                        snapshot,
                        row.id,
                        row.reasons
                            .iter()
                            .map(|reason| reason.description().into())
                            .collect(),
                    );
                }
                return Ok(Outcome::Flag);
            }
            Some(Action::Activate) if !self.show_docker => {
                if let Some((_, report)) = &self.filesystem
                    && let Some(id) = self.rows.get(self.cursor).copied()
                    && !report.members(id).is_empty()
                {
                    self.group = Some(id);
                    self.cursor = 0;
                    self.rows(None);
                }
            }
            _ => return Ok(Outcome::Wait),
        }
        Ok(Outcome::Redraw)
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: TerminalPalette,
        glyphs: Glyphs,
        selection: &CleanupSelection,
    ) {
        if area.is_empty() {
            return;
        }
        let panel = palette.ratatui(StyleRole::Panel);
        let focus = palette
            .ratatui(StyleRole::Focus)
            .add_modifier(Modifier::REVERSED);
        let header = if self.show_docker {
            "Docker objects"
        } else {
            "Filesystem cleanup candidates"
        };
        let revision = self
            .filesystem_revision
            .filter(|_| !self.show_docker)
            .map_or_else(String::new, |rev| format!(" | revision {}", rev.0));
        let header = format!(
            "{header} | {} flagged{revision}",
            selection.filesystem().len() + selection.docker().len()
        );
        frame.render_widget(Paragraph::new(header).style(panel), line(area, 0));
        let details = if area.height >= 8 { 3 } else { 1 };
        self.page = usize::from(area.height.saturating_sub(details + 2));
        let start = self.cursor.saturating_sub(self.page.saturating_sub(1));
        if self.show_docker {
            match &self.docker {
                Some(Ok(inventory)) => {
                    for (offset, object) in inventory
                        .objects
                        .iter()
                        .skip(start)
                        .take(self.page)
                        .enumerate()
                    {
                        let selected = start + offset == self.cursor;
                        let flagged = selection
                            .docker()
                            .iter()
                            .any(|old| old.object_ref == object.object_ref);
                        let label = format!(
                            "{:?} {} | {:?}",
                            object.object_ref.kind(),
                            object
                                .names
                                .first()
                                .map_or_else(|| object.object_ref.id(), String::as_str),
                            object.disposition
                        );
                        draw_row(
                            frame,
                            area,
                            offset,
                            selected,
                            flagged,
                            &escaped(&label, glyphs),
                            panel,
                            focus,
                        );
                    }
                    let body = self.object().map_or_else(|| "No Docker objects".into(), |object| {
                        format!("Context {} | size {} B | {:?}\n{} container refs | {} dependent images", inventory.context.name(), object.size.map_or_else(|| "?".into(), |size| size.to_string()), object.reclaim, object.containers.len(), object.dependent_images.len())
                    });
                    frame.render_widget(
                        Paragraph::new(escaped_lines(&body, glyphs)).wrap(Wrap { trim: false }),
                        detail_area(area, details),
                    );
                }
                Some(Err(error)) => frame.render_widget(
                    Paragraph::new(escaped(error, glyphs)).wrap(Wrap { trim: false }),
                    detail_area(area, details),
                ),
                None => {
                    frame.render_widget(Paragraph::new("Loading Docker inventory…"), line(area, 1))
                }
            }
        } else if let Some((_, report)) = &self.filesystem {
            for (offset, id) in self.rows.iter().skip(start).take(self.page).enumerate() {
                if let Some(row) = report.candidate(*id) {
                    let selected = start + offset == self.cursor;
                    let flagged = self.flags.contains(id);
                    draw_row(
                        frame,
                        area,
                        offset,
                        selected,
                        flagged,
                        &escape_label(row.path.as_os_str(), glyphs),
                        panel,
                        focus,
                    );
                }
            }
            let estimate = self.reclaim.map_or_else(|| "unknown".into(), query::bytes);
            let mut body = format!("Estimated reclaim {estimate} B");
            if let Some(row) = self
                .rows
                .get(self.cursor)
                .and_then(|id| report.candidate(*id))
            {
                body = format!(
                    "{} | {}\n{body}",
                    row.reasons
                        .iter()
                        .map(|reason| reason.description())
                        .collect::<Vec<_>>()
                        .join(", "),
                    row.coverage.as_str()
                );
            } else {
                body = "No cleanup candidates".into();
            }
            frame.render_widget(
                Paragraph::new(body).wrap(Wrap { trim: false }),
                detail_area(area, details),
            );
        } else {
            frame.render_widget(Paragraph::new("Preparing candidates…"), line(area, 1));
        }
        let key = |action| self.input.key_label(Context::Cleanup, action);
        let footer = format!(
            "{} Help  {} FS/Docker  {} Flag  {} Review  Esc Back",
            key(Action::ToggleHelp),
            key(Action::SwitchCandidates),
            key(Action::ToggleMark),
            key(Action::ReviewCleanup)
        );
        frame.render_widget(
            Paragraph::new(footer.colorize_shortcuts(
                &self.input,
                Context::Cleanup,
                palette.shortcut_ratatui(),
            ))
            .style(panel),
            line(area, area.height - 1),
        );
        self.help.set_key_style(palette.shortcut_ratatui());
        self.help.draw(
            area,
            frame.buffer_mut(),
            panel,
            &self.input,
            Context::Cleanup,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_row(
    frame: &mut Frame<'_>,
    area: Rect,
    offset: usize,
    selected: bool,
    flagged: bool,
    label: &str,
    panel: ratatui::style::Style,
    focus: ratatui::style::Style,
) {
    let cursor = if selected { '>' } else { ' ' };
    let flag = if flagged { '*' } else { ' ' };
    path_header(
        frame.buffer_mut(),
        line(area, 1 + offset as u16),
        &format!("{cursor}{flag} "),
        label,
        if selected { focus } else { panel },
    );
}

fn line(area: Rect, offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(offset),
        area.width,
        u16::from(offset < area.height),
    )
}

fn detail_area(area: Rect, height: u16) -> Rect {
    let height = height.min(area.height.saturating_sub(2));
    Rect::new(
        area.x,
        area.bottom().saturating_sub(height + 1),
        area.width,
        height,
    )
}

fn escaped(value: &str, glyphs: Glyphs) -> String {
    escape_label(value.as_ref(), glyphs)
}
fn escaped_lines(value: &str, glyphs: Glyphs) -> String {
    value
        .lines()
        .map(|line| escaped(line, glyphs))
        .collect::<Vec<_>>()
        .join("\n")
}

enum ReviewState {
    Planning(Job<CleanupPlan>),
    Ready,
    Executing(Job<Execution>),
}

struct Execution {
    results: CleanupResults,
    snapshot: Option<Arc<Snapshot>>,
    pending: Vec<PathBuf>,
}

pub(super) struct Review {
    snapshot: Option<Arc<Snapshot>>,
    index: Option<Client>,
    revision: Option<Revision>,
    explicit_mode: Option<CleanupMode>,
    view: Option<super::cleanup_review::CleanupReview>,
    state: ReviewState,
    input: Input,
    help: ShortcutHelp,
}

impl Review {
    #[cfg(test)]
    pub(super) fn plan(&self) -> &CleanupPlan {
        self.view.as_ref().and_then(|view| view.plan()).unwrap()
    }

    pub fn open(
        selection: CleanupSelection,
        snapshot: Option<Arc<Snapshot>>,
        revision: Option<Revision>,
        local: bool,
        index: Option<Client>,
        vim: bool,
        explicit_mode: Option<CleanupMode>,
    ) -> io::Result<Self> {
        Self::open_impl(
            selection,
            snapshot,
            revision,
            local,
            index,
            vim,
            explicit_mode,
            false,
        )
    }

    pub fn open_provider_preview(selection: CleanupSelection, vim: bool) -> io::Result<Self> {
        Self::open_impl(selection, None, None, false, None, vim, None, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_impl(
        selection: CleanupSelection,
        snapshot: Option<Arc<Snapshot>>,
        revision: Option<Revision>,
        local: bool,
        index: Option<Client>,
        vim: bool,
        explicit_mode: Option<CleanupMode>,
        read_only: bool,
    ) -> io::Result<Self> {
        let source = snapshot.clone();
        let mode = explicit_mode.unwrap_or(CleanupMode::Trash);
        let parent = TraceContext::current();
        let work = Job::start(move || {
            let origin = match (&source, local) {
                (Some(_), true) => "local",
                (Some(_), false) => "indexed",
                (None, _) => "provider",
            };
            let operation = telemetry::operation_with_parent("tui.review.plan", &parent);
            operation.attribute("review.source", origin);
            let attached = operation.attach();
            let _active = REVIEW_ACTIVE.enter();
            let plan = match (&source, local) {
                (Some(source), false) => selection.preview_indexed(source, mode),
                _ => selection.plan(source.as_deref(), mode),
            };
            let plan = if read_only {
                plan.into_read_only_preview()
            } else {
                plan
            };
            if telemetry::enabled() {
                REVIEW_TARGETS.record(
                    plan.rows().len() as u64,
                    &[KeyValue::new("review.source", origin)],
                );
            }
            drop(attached);
            operation.finish(TraceOutcome::Success);
            plan
        })?;
        review_action("opened");
        Ok(Self {
            snapshot,
            index,
            revision,
            explicit_mode,
            view: None,
            state: ReviewState::Planning(work),
            input: Input::new(vim),
            help: ShortcutHelp::default(),
        })
    }

    pub fn poll(
        &mut self,
        selection: &mut CleanupSelection,
    ) -> io::Result<(bool, Option<Arc<Snapshot>>)> {
        match &self.state {
            ReviewState::Planning(work) => {
                let Some(plan) = work.poll()? else {
                    return Ok((false, None));
                };
                let view = super::cleanup_review::CleanupReview::new(plan);
                self.view = Some(if self.explicit_mode.is_some() {
                    view.with_default_no()
                } else {
                    view
                });
                self.state = ReviewState::Ready;
                Ok((true, None))
            }
            ReviewState::Executing(work) => {
                let Some(Execution {
                    results,
                    snapshot,
                    pending,
                }) = work.poll()?
                else {
                    return Ok((false, None));
                };
                for result in &results.items {
                    if matches!(
                        result.outcome,
                        CleanupOutcome::Trashed | CleanupOutcome::Removed | CleanupOutcome::Gone
                    ) {
                        selection.unflag(&result.target);
                    }
                    for path in &result.changed_paths {
                        selection.unflag(&CleanupTarget::Filesystem(path.clone()));
                    }
                }
                let view = self
                    .view
                    .as_mut()
                    .expect("review captured before execution");
                if self.index.is_some() {
                    view.finish_with_reconciliation(results, pending);
                } else {
                    view.finish(results);
                }
                self.state = ReviewState::Ready;
                Ok((true, snapshot))
            }
            ReviewState::Ready => Ok((
                self.view
                    .as_mut()
                    .is_some_and(|view| view.poll_allocations()),
                None,
            )),
        }
    }

    pub fn keyboard(&self) -> bool {
        self.explicit_mode.is_some()
    }

    pub fn busy(&self) -> bool {
        !matches!(self.state, ReviewState::Ready)
    }

    pub fn executing(&self) -> bool {
        matches!(self.state, ReviewState::Executing(_))
    }

    fn context(&self) -> Context {
        match &self.state {
            ReviewState::Planning(_) => Context::CleanupProgress,
            ReviewState::Executing(_) => Context::CleanupApplying,
            ReviewState::Ready => self
                .view
                .as_ref()
                .map_or(Context::CleanupReview, |view| view.context()),
        }
    }

    pub fn event(&mut self, event: &Event) -> io::Result<Outcome> {
        use super::cleanup_review::ReviewEvent;

        let context = self.context();
        if let Some(outcome) = self.help.event(&mut self.input, event, context) {
            return Ok(outcome);
        }
        if matches!(event, Event::FocusLost) {
            self.input.clear();
        }
        match (&self.state, &mut self.view) {
            (ReviewState::Planning(_), _) if matches!(event, Event::Key(key) if self.input.resolve(*key, context) == Some(Action::Escape)) =>
            {
                review_action("closed");
                Ok(Outcome::Quit)
            }
            (ReviewState::Ready, Some(view)) => Ok(match view.event(&mut self.input, event) {
                ReviewEvent::Wait => Outcome::Wait,
                ReviewEvent::Redraw => Outcome::Redraw,
                ReviewEvent::Close => {
                    review_action("closed");
                    Outcome::Quit
                }
                ReviewEvent::Confirmed(confirmed) => {
                    review_action("confirmed");
                    let parent = TraceContext::current();
                    let source = self.snapshot.clone();
                    let index = self.index.clone();
                    self.state = ReviewState::Executing(Job::start(move || {
                        let operation =
                            telemetry::operation_with_parent("tui.review.execute", &parent);
                        let attached = operation.attach();
                        let _active = REVIEW_ACTIVE.enter();
                        let mut refreshed = None;
                        let mut pending = Vec::new();
                        let report = confirmed.execute(&DockerEngine::default(), |root: &Path| {
                            let scanned =
                                NativeSnapshotProvider
                                    .scan(root, source.as_deref(), |_| ControlFlow::Continue(()));
                            let reconciled = index
                                .as_ref()
                                .map(|client| {
                                    tokio::runtime::Builder::new_current_thread()
                                        .enable_all()
                                        .build()
                                        .map_err(|error| error.to_string())?
                                        .block_on(client.reconcile_after_local_mutation(root))
                                        .or_else(|error| {
                                            if matches!(
                                                error,
                                                crate::api::Error::ReconcileStillRunning
                                            ) {
                                                pending.push(root.into());
                                                Ok(())
                                            } else {
                                                Err(error)
                                            }
                                        })
                                        .map_err(|error| error.to_string())
                                })
                                .transpose();
                            refreshed = Some(Arc::new(scanned.map_err(|error| error.to_string())?));
                            reconciled?;
                            Ok(())
                        });
                        let failed = report.refresh.iter().any(|refresh| refresh.error.is_some())
                            || report
                                .items
                                .iter()
                                .any(|item| matches!(item.outcome, CleanupOutcome::Failed(_)));
                        let disposition = if failed {
                            "failed"
                        } else if !pending.is_empty() {
                            "pending"
                        } else {
                            "complete"
                        };
                        operation.attribute("review.disposition", disposition);
                        operation.event(Severity::Info, "tui.review.completed", &[]);
                        drop(attached);
                        operation.finish(if failed {
                            TraceOutcome::Error
                        } else {
                            TraceOutcome::Success
                        });
                        Execution {
                            results: report,
                            snapshot: refreshed,
                            pending,
                        }
                    })?);
                    Outcome::Redraw
                }
            }),
            _ => Ok(Outcome::Redraw),
        }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: TerminalPalette,
        glyphs: Glyphs,
    ) {
        if area.is_empty() {
            return;
        }
        let area = if self.keyboard() && area.width > 42 && area.height > 12 {
            let horizontal_margin = if area.width >= 60 { 8 } else { 2 };
            let vertical_margin = if area.height >= 20 { 8 } else { 2 };
            let width = area.width.saturating_sub(horizontal_margin).min(88);
            let maximum = area.height.saturating_sub(vertical_margin);
            let height = self
                .view
                .as_ref()
                .map_or(maximum, |view| view.preferred_height(maximum));
            Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            )
        } else {
            area
        };
        let panel = palette.ratatui(StyleRole::Panel);
        let context = self.context();
        let review_area = if let Some(revision) = self.revision {
            frame.render_widget(
                Paragraph::new(format!("Reviewed index revision {}", revision.0)).style(panel),
                line(area, 0),
            );
            Rect::new(area.x, area.y + 1, area.width, area.height - 1)
        } else {
            area
        };
        match (&self.state, &mut self.view) {
            (ReviewState::Ready, Some(view)) => {
                view.draw(review_area, frame.buffer_mut(), panel, glyphs)
            }
            (ReviewState::Planning(_), _) => frame.render_widget(
                Paragraph::new(
                    "Checking selected targets…  Esc Cancel  ? Help".colorize_shortcuts(
                        &self.input,
                        context,
                        palette.shortcut_ratatui(),
                    ),
                )
                .style(panel),
                review_area,
            ),
            (ReviewState::Executing(_), _) => frame.render_widget(
                Paragraph::new("Applying confirmed cleanup and refreshing…").style(panel),
                review_area,
            ),
            _ => {}
        }
        self.help.set_key_style(palette.shortcut_ratatui());
        self.help
            .draw(review_area, frame.buffer_mut(), panel, &self.input, context);
    }
}

#[cfg(test)]
mod tests;
