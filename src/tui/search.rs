use std::{
    io,
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use crossterm::event::Event;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::Modifier,
    widgets::{Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    cleanup::FilesystemMark,
    index::Revision,
    loading::{LoadingKind, LoadingSource, LoadingTracker},
    map::{Glyphs, StyleRole, escape_label},
    palette::TerminalPalette,
    query::{self, Backend, Filters, Hit, Page, Query, View},
    snapshot::{EntryId, EntryKind, Snapshot},
    telemetry::{self, Context as TraceContext},
};

use super::{
    Direction, FrameError, Options, Outcome,
    input::{Action, Context, Input, KeyboardShortcutTextColorized, LineEditor, ShortcutHelp},
    terminal::run_query,
    widgets::path_header,
};

const DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

type Result<T> = std::result::Result<T, query::Error>;

pub fn run_search(
    backend: Box<dyn Backend>,
    query: Query,
    filter_text: String,
    limit: u32,
    options: Options,
    palette: TerminalPalette,
    vim: bool,
) -> std::result::Result<(), FrameError> {
    run_search_at(
        backend,
        query,
        filter_text,
        limit,
        options,
        palette,
        vim,
        None,
        NonZeroU16::new(20).unwrap(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Query launch options shared with the CLI"
)]
pub fn run_search_at(
    backend: Box<dyn Backend>,
    query: Query,
    filter_text: String,
    limit: u32,
    options: Options,
    palette: TerminalPalette,
    vim: bool,
    client: Option<crate::api::Client>,
    fps: NonZeroU16,
) -> std::result::Result<(), FrameError> {
    let search = SearchPane::open(backend, query, filter_text, limit, vim, client.is_some())?;
    run_query(search, client, options, palette, vim, fps)
}

enum Request {
    Page(Query, u32, Option<String>),
    Jump(Box<Hit>, Revision),
    Map(PathBuf),
}

enum Reply {
    Page(Result<Page>),
    Jump(Result<(PathBuf, Revision, EntryId, Snapshot)>),
    Map(Result<(Revision, Snapshot)>),
}

struct Worker {
    jobs: Option<Sender<(Request, TraceContext, u64, u64)>>,
    results: Receiver<(Reply, u64, u64)>,
    cancelled: Arc<AtomicBool>,
    changes: Option<Arc<AtomicU64>>,
    invalidations: Option<Arc<AtomicU64>>,
    progress: Option<query::LiveProgress>,
}

impl Worker {
    fn start(backend: Box<dyn Backend>) -> io::Result<Self> {
        let changes = backend.changes();
        let invalidations = backend.invalidations();
        let progress = backend.live_progress();
        let (jobs, next) = mpsc::channel::<(Request, TraceContext, u64, u64)>();
        let (done, results) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        thread::Builder::new()
            .name("zdirstat-query".into())
            .spawn(move || {
                let cancelled = || stop.load(Ordering::Relaxed);
                while let Ok((job, context, generation, invalidation)) = next.recv() {
                    let _attached = context.attach();
                    let reply = match job {
                        Request::Page(query, limit, cursor) => {
                            Reply::Page(backend.page(&query, limit, cursor.as_deref(), &cancelled))
                        }
                        Request::Jump(hit, revision) => {
                            Reply::Jump(query::cancelled(&cancelled).and_then(|()| {
                                let snapshot = backend.jump(&hit, revision, &cancelled)?;
                                query::cancelled(&cancelled)?;
                                Ok((hit.root, revision, hit.indexed.entry.id, snapshot))
                            }))
                        }
                        Request::Map(root) => Reply::Map(backend.live_snapshot(&root, &cancelled)),
                    };
                    if done.send((reply, generation, invalidation)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            cancelled,
            changes,
            invalidations,
            progress,
        })
    }

    fn submit(&self, command: Request) -> io::Result<()> {
        self.cancelled.store(false, Ordering::Relaxed);
        self.jobs
            .as_ref()
            .expect("the search worker is open until drop")
            .send((
                command,
                TraceContext::current(),
                self.generation(),
                self.invalidation(),
            ))
            .map_err(io::Error::other)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn generation(&self) -> u64 {
        self.changes
            .as_ref()
            .map_or(0, |changes| changes.load(Ordering::Acquire))
    }

    fn invalidation(&self) -> u64 {
        self.invalidations
            .as_ref()
            .map_or_else(|| self.generation(), |value| value.load(Ordering::Acquire))
    }

    fn reply(&self) -> io::Result<Option<(Reply, u64, u64)>> {
        match self.results.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
        drop(self.jobs.take());
        if telemetry::enabled() {
            // Allow a cancelled query to finish its spans before terminal
            // teardown and provider shutdown, even when the reply is unused.
            let deadline = Instant::now() + DRAIN_TIMEOUT;
            while Instant::now() < deadline {
                if self
                    .results
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Text,
    Filters,
    Results,
}

impl Focus {
    fn next(self, forward: bool) -> Self {
        use Focus::*;
        match (self, forward) {
            (Text, true) | (Results, false) => Filters,
            (Filters, true) | (Text, false) => Results,
            (Results, true) | (Filters, false) => Text,
        }
    }
}

struct Search {
    input: Input,
    help: ShortcutHelp,
    text: LineEditor,
    filters: LineEditor,
    focus: Focus,
    query: Query,
    limit: u32,
    page: Option<Page>,
    cursor: Option<String>,
    previous: Vec<Option<String>>,
    requested: Option<String>,
    pending: bool,
    loading: LoadingTracker,
    loading_frame: usize,
    next_loading_frame: Instant,
    cancelled: bool,
    selection: usize,
    message: Option<(String, StyleRole)>,
    intent: Outcome,
    flags: Vec<FilesystemMark>,
    scope_blocked: bool,
    has_searched: bool,
    source_active: bool,
}

pub(super) struct SearchPane {
    view: Search,
    worker: Worker,
    jump: Option<(PathBuf, Revision, EntryId, Snapshot)>,
    flag_pending: bool,
    flag: Option<(Revision, EntryId, Snapshot)>,
    seen_generation: u64,
    seen_invalidation: u64,
    map_root: Option<PathBuf>,
    map_visible: bool,
    map_update: Option<(Revision, Snapshot)>,
    map_invalidated: bool,
}

impl SearchPane {
    #[cfg(test)]
    pub(super) fn test_results_ready(&self) -> bool {
        !self.view.pending
            && self
                .view
                .page
                .as_ref()
                .is_some_and(|page| !page.hits.is_empty())
    }

    pub fn scope(&self) -> Option<&Path> {
        self.view.query.scope.as_deref()
    }

    pub fn open(
        backend: Box<dyn Backend>,
        query: Query,
        filters: String,
        limit: u32,
        vim: bool,
        workspace: bool,
    ) -> std::result::Result<Self, FrameError> {
        if query.text.to_str().is_none() {
            return Err(
                "interactive query text must be Unicode; use a pattern for native names".into(),
            );
        }
        let worker = Worker::start(backend)?;
        let seen_generation = worker.generation();
        let seen_invalidation = worker.invalidation();
        let mut view = Search::new(query, filters, limit, vim);
        if workspace {
            view.loading.update(LoadingKind::RemoteIndex, 0, None);
        }
        view.input.set_workspace_available(workspace, workspace);
        if view.query.text.is_empty() && view.query.view != View::List {
            view.focus = Focus::Text;
        } else {
            view.submit(&worker, None, false);
        }
        Ok(Self {
            view,
            worker,
            jump: None,
            flag_pending: false,
            flag: None,
            seen_generation,
            seen_invalidation,
            map_root: None,
            map_visible: false,
            map_update: None,
            map_invalidated: false,
        })
    }

    pub fn set_vim(&mut self, vim: bool) {
        self.view.input.set_vim(vim);
        self.view.text.set_vim(vim);
        self.view.filters.set_vim(vim);
    }

    pub fn reset_input(&mut self) {
        self.view.input.clear();
    }

    /// Drop results tied to an untrusted index revision without losing the
    /// search editor, caret, focus, or shortcut-help modal.
    pub(super) fn suspend_index(&mut self) {
        self.worker.cancel();
        self.view.scope_blocked = true;
        self.view.source_active = false;
        self.view.pending = false;
        self.view.cancelled = true;
        self.view.page = None;
        self.view.cursor = None;
        self.view.previous.clear();
        self.view.requested = None;
        self.view.selection = 0;
        self.view.message = Some((
            "Index changed; waiting for a verified scope".into(),
            StyleRole::Warning,
        ));
        self.jump = None;
        self.map_update = None;
        self.map_invalidated = true;
        self.flag = None;
        self.flag_pending = false;
    }

    pub(super) fn rebind_index(
        &mut self,
        backend: Box<dyn Backend>,
        scope: PathBuf,
    ) -> io::Result<()> {
        let worker = Worker::start(backend)?;
        let retired = std::mem::replace(&mut self.worker, worker);
        // Telemetry draining on Worker::drop can wait; keep it off the TUI.
        let _ = thread::Builder::new()
            .name("zdirstat-query-retire".into())
            .spawn(move || drop(retired));
        self.view.query.scope = Some(scope);
        self.seen_generation = self.worker.generation();
        self.seen_invalidation = self.worker.invalidation();
        self.map_root = None;
        self.map_update = None;
        self.view.scope_blocked = false;
        self.view.source_active = false;
        self.view.pending = false;
        self.view.cancelled = false;
        self.view.message = Some((
            "Index refreshed; press Enter to search".into(),
            StyleRole::Warning,
        ));
        Ok(())
    }

    pub fn jump_changed(&mut self) {
        self.view.message = Some((
            "That result changed. Use / and Enter to refresh.".into(),
            StyleRole::Warning,
        ));
    }

    pub fn poll(&mut self) -> io::Result<bool> {
        if self.view.scope_blocked {
            return Ok(false);
        }
        let mut progress_changed = false;
        if let Some(source) = &self.worker.progress {
            let progress = source.tracker.progress();
            let active = source.active.load(Ordering::Acquire);
            progress_changed =
                self.view.loading.progress() != progress || self.view.source_active != active;
            self.view
                .loading
                .update(progress.kind, progress.completed, progress.total);
            self.view.source_active = active;
        }
        let generation = self.worker.generation();
        let changed = generation != self.seen_generation;
        let invalidation = self.worker.invalidation();
        let invalidated = invalidation != self.seen_invalidation;
        if changed {
            self.seen_generation = generation;
        }
        if invalidated {
            self.seen_invalidation = invalidation;
            self.view.page = None;
            self.view.cursor = None;
            self.view.previous.clear();
            self.jump = None;
            self.flag = None;
            self.flag_pending = false;
            self.map_update = None;
            self.map_invalidated = self.map_root.is_some();
            if self.view.pending {
                self.worker.cancel();
            }
        }
        if (changed || invalidated) && !self.view.pending {
            self.request_latest();
        }
        let Some((reply, requested_generation, requested_invalidation)) = self.worker.reply()?
        else {
            return Ok(progress_changed
                || changed
                || invalidated
                || self.view.animate_loading(Instant::now()));
        };
        if requested_invalidation != self.worker.invalidation() {
            self.view.pending = false;
            self.request_latest();
            return Ok(true);
        }
        if requested_generation != self.worker.generation() {
            self.view.pending = false;
            match reply {
                Reply::Page(Ok(page)) => {
                    self.view.receive(Reply::Page(Ok(page)));
                }
                Reply::Map(Ok(map)) if self.map_visible => self.map_update = Some(map),
                _ => {}
            }
            self.request_latest();
            return Ok(true);
        }
        if let Reply::Map(result) = reply {
            self.view.pending = false;
            match result {
                Ok(map) if self.map_visible => self.map_update = Some(map),
                Ok(_) => {}
                Err(error) if !matches!(error, query::Error::Cancelled) => {
                    self.view.message = Some((error.to_string(), StyleRole::Error));
                    self.map_invalidated = true;
                }
                Err(_) => {}
            }
            return Ok(true);
        }
        let flag = std::mem::take(&mut self.flag_pending);
        if let Some((root, revision, selected, snapshot)) = self.view.receive(reply) {
            if flag {
                self.flag = Some((revision, selected, snapshot));
            } else {
                self.jump = Some((root, revision, selected, snapshot));
            }
        }
        Ok(true)
    }

    pub fn take_jump(&mut self) -> Option<(PathBuf, Revision, EntryId, Snapshot)> {
        if self.view.help.is_open() {
            None
        } else {
            let jump = self.jump.take();
            if self.worker.changes.is_some()
                && let Some((root, ..)) = &jump
            {
                self.map_root = Some(root.clone());
            }
            jump
        }
    }

    fn request_latest(&mut self) {
        if self.map_visible
            && let Some(root) = self.map_root.clone()
        {
            self.view
                .start(&self.worker, Request::Map(root), "Refreshing map");
        } else if self.view.has_searched {
            self.view.submit(&self.worker, None, false);
        }
    }

    pub(super) fn set_map_visible(&mut self, visible: bool) {
        self.map_visible = visible;
    }
    pub(super) fn take_live_map(&mut self) -> Option<(Revision, Snapshot)> {
        self.map_update.take()
    }
    pub(super) fn take_map_invalidation(&mut self) -> Option<PathBuf> {
        if std::mem::take(&mut self.map_invalidated) {
            self.map_root.clone()
        } else {
            None
        }
    }

    pub fn flag_selected(&mut self) {
        if !self.view.pending
            && let Some(page) = &self.view.page
            && let Some(hit) = page.hits.get(self.view.selection)
        {
            self.view.start(
                &self.worker,
                Request::Jump(Box::new(hit.clone()), page.revision),
                "Checking indexed path",
            );
            self.flag_pending = self.view.pending;
        }
    }

    pub fn take_flag(&mut self) -> Option<(Revision, EntryId, Snapshot)> {
        if self.view.help.is_open() {
            None
        } else {
            self.flag.take()
        }
    }

    pub fn set_flags(&mut self, flags: Vec<FilesystemMark>) {
        self.view.flags = flags;
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: TerminalPalette,
        glyphs: Glyphs,
    ) {
        self.view.draw_in(frame, area, palette, glyphs);
    }

    pub fn event(&mut self, event: &Event) -> Outcome {
        if self.view.event(event, &self.worker) {
            return Outcome::Quit;
        }
        let intent = std::mem::replace(&mut self.view.intent, Outcome::Wait);
        if self.view.scope_blocked && matches!(intent, Outcome::Flag | Outcome::Review) {
            return Outcome::Redraw;
        }
        match intent {
            Outcome::Wait => Outcome::Redraw,
            action => action,
        }
    }
}

impl Search {
    fn new(query: Query, filters: String, limit: u32, vim: bool) -> Self {
        Self {
            input: Input::new(vim),
            help: ShortcutHelp::default(),
            text: LineEditor::new(query.text.to_string_lossy().into_owned(), vim),
            filters: LineEditor::new(filters, vim),
            focus: Focus::Results,
            query,
            limit,
            page: None,
            cursor: None,
            previous: Vec::new(),
            requested: None,
            pending: false,
            loading: LoadingTracker::new(LoadingKind::LocalIndex),
            loading_frame: 0,
            next_loading_frame: Instant::now(),
            cancelled: false,
            selection: 0,
            message: None,
            intent: Outcome::Wait,
            flags: Vec::new(),
            scope_blocked: false,
            has_searched: false,
            source_active: false,
        }
    }

    fn editor(&mut self) -> Option<&mut LineEditor> {
        match self.focus {
            Focus::Text => Some(&mut self.text),
            Focus::Filters => Some(&mut self.filters),
            Focus::Results => None,
        }
    }

    fn context(&mut self) -> Context {
        self.editor()
            .map_or(Context::Search, |editor| Context::Editor(editor.mode()))
    }

    fn submit(&mut self, worker: &Worker, cursor: Option<String>, apply: bool) {
        if self.pending || self.scope_blocked {
            return;
        }
        self.has_searched = true;
        if apply {
            match Filters::parse(self.filters.text()) {
                Ok(filters) => self.query.filters = filters,
                Err(error) => {
                    self.message = Some((error.to_string(), StyleRole::Error));
                    return;
                }
            }
            self.query.text = self.text.text().into();
            self.focus = Focus::Results;
            self.input.clear();
            self.previous.clear();
            self.cursor = None;
            self.page = None;
        }
        self.requested = cursor.clone();
        self.start(
            worker,
            Request::Page(self.query.clone(), self.limit, cursor),
            "Searching index",
        );
    }

    fn start(&mut self, worker: &Worker, command: Request, label: &str) {
        match worker.submit(command) {
            Ok(()) => {
                self.pending = true;
                self.loading.reset();
                self.loading_frame = 0;
                self.next_loading_frame = Instant::now();
                self.cancelled = false;
                self.message = Some((format!("{label}…"), StyleRole::Focus));
            }
            Err(error) => self.message = Some((error.to_string(), StyleRole::Error)),
        }
    }

    fn animate_loading(&mut self, now: Instant) -> bool {
        if !(self.pending || self.source_active) || self.cancelled || now < self.next_loading_frame
        {
            return false;
        }
        self.loading_frame = self.loading_frame.wrapping_add(1);
        self.next_loading_frame = now + Duration::from_millis(100);
        true
    }

    fn receive(&mut self, reply: Reply) -> Option<(PathBuf, Revision, EntryId, Snapshot)> {
        self.pending = false;
        if self.cancelled {
            self.message = Some(("Cancelled".into(), StyleRole::Warning));
            return None;
        }
        self.message = None;
        let error = match reply {
            Reply::Page(Ok(page)) => {
                let cursor = self.requested.take();
                if self
                    .previous
                    .last()
                    .is_some_and(|previous| *previous == cursor)
                {
                    self.previous.pop();
                } else if self.cursor != cursor {
                    self.previous.push(self.cursor.clone());
                }
                self.cursor = cursor;
                self.selection = 0;
                self.page = Some(page);
                return None;
            }
            Reply::Jump(Ok(jump)) => {
                self.input.clear();
                return Some(jump);
            }
            Reply::Page(Err(error)) | Reply::Jump(Err(error)) | Reply::Map(Err(error)) => error,
            Reply::Map(Ok(_)) => return None,
        };
        let hint = if matches!(error, query::Error::Changed { .. } | query::Error::Restart) {
            " (/ then Enter to refresh)"
        } else {
            ""
        };
        self.message = Some((format!("{error}{hint}"), StyleRole::Error));
        None
    }

    fn event(&mut self, event: &Event, worker: &Worker) -> bool {
        let context = self.context();
        if self.help.event(&mut self.input, event, context).is_some() {
            return false;
        }
        let key = match event {
            Event::Key(key) => *key,
            Event::Paste(text) => {
                self.input.clear();
                if let Some(editor) = self.editor() {
                    editor.paste(text);
                }
                return false;
            }
            Event::FocusLost => {
                self.input.clear();
                return false;
            }
            _ => return false,
        };
        let Some(action) = self.input.resolve(key, context) else {
            return false;
        };
        if let Some(editor) = self.editor()
            && editor.apply(action)
        {
            return false;
        }
        let rows = self.page.as_ref().map_or(0, |page| page.hits.len());
        match action {
            Action::Quit => return true,
            Action::Escape if self.pending => {
                worker.cancel();
                self.cancelled = true;
                self.message = Some(("Cancelling…".into(), StyleRole::Warning));
            }
            Action::Escape if self.focus == Focus::Results => return true,
            Action::Escape => self.focus = Focus::Results,
            Action::Filter => {
                self.focus = if self.query.view == View::List {
                    Focus::Filters
                } else {
                    Focus::Text
                };
            }
            Action::FocusNext | Action::FocusPrevious => {
                let forward = action == Action::FocusNext;
                self.focus = self.focus.next(forward);
                if self.focus == Focus::Text && self.query.view == View::List {
                    self.focus = self.focus.next(forward);
                }
            }
            Action::PasteClipboard => match super::config::read_clipboard() {
                Ok(text) => {
                    if let Some(editor) = self.editor() {
                        editor.paste(&text);
                    }
                }
                Err(error) => {
                    self.message = Some((
                        format!("Could not read clipboard ({error})"),
                        StyleRole::Error,
                    ));
                }
            },
            Action::Activate if self.focus != Focus::Results => self.submit(worker, None, true),
            Action::Activate if !self.pending => {
                if let Some(page) = &self.page
                    && let Some(hit) = page.hits.get(self.selection)
                {
                    self.start(
                        worker,
                        Request::Jump(Box::new(hit.clone()), page.revision),
                        "Opening indexed map",
                    );
                }
            }
            Action::ToggleMark => self.intent = Outcome::Flag,
            Action::ReviewCleanup => self.intent = Outcome::Review,
            Action::PageUp | Action::Move(Direction::Left) if self.focus == Focus::Results => {
                if let Some(cursor) = self.previous.last().cloned() {
                    self.submit(worker, cursor, false);
                }
            }
            Action::PageDown | Action::Move(Direction::Right) if self.focus == Focus::Results => {
                if let Some(cursor) = self.page.as_ref().and_then(|page| page.next.clone()) {
                    self.submit(worker, Some(cursor), false);
                }
            }
            Action::Move(Direction::Up) => self.selection = self.selection.saturating_sub(1),
            Action::Move(Direction::Down) => {
                self.selection = (self.selection + 1).min(rows.saturating_sub(1))
            }
            Action::First => self.selection = 0,
            Action::Last => self.selection = rows.saturating_sub(1),
            _ => {}
        }
        if context != self.context() {
            self.input.clear();
        }
        false
    }

    fn draw_in(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: TerminalPalette,
        glyphs: Glyphs,
    ) {
        let style = |role| palette.ratatui(role);
        frame.buffer_mut().set_style(area, style(StyleRole::Canvas));
        if area.is_empty() {
            return;
        }
        let view = match self.query.view {
            View::Search => "Search",
            View::Locate => "Locate",
            View::List => "List",
        };
        let scope = self.query.scope.as_ref().map_or_else(
            || "all indexed roots".to_string(),
            |path| escape_label(path.as_os_str(), glyphs),
        );
        let context = self.context();
        let key = |action| self.input.key_label(context, action);
        let show_text = self.query.view != View::List;
        let status_row = if show_text { 3 } else { 2 };
        let footer = u16::from(area.height > 1);
        let header = (area.height - footer).min(status_row + 1);
        let body = Rect {
            y: area.y + header,
            height: area.height.saturating_sub(header + footer),
            ..area
        };
        path_header(
            frame.buffer_mut(),
            row(area, 0),
            &format!("{view}  |  "),
            &scope,
            style(StyleRole::Focus),
        );

        let editors = [
            ("Query", &self.text, Focus::Text),
            ("Filters", &self.filters, Focus::Filters),
        ];
        for (i, (label, editor, focus)) in editors
            .into_iter()
            .skip(usize::from(!show_text))
            .enumerate()
        {
            let active = self.focus == focus;
            let region = row(area, 1 + i as u16);
            if region.height > 0 && region.y < area.bottom() - footer {
                field(
                    frame,
                    region,
                    label,
                    editor,
                    active && !self.help.is_open(),
                    style(if active {
                        StyleRole::Focus
                    } else {
                        StyleRole::Text
                    }),
                    glyphs,
                );
            }
        }

        let status = if (self.pending || self.source_active) && !self.cancelled {
            (
                crate::loading::progress_line_for_width(
                    self.loading.progress(),
                    self.loading_frame,
                    glyphs == Glyphs::Utf8,
                    usize::from(area.width),
                ),
                StyleRole::Focus,
            )
        } else {
            self.message.clone().unwrap_or_else(|| {
                let content = self.page.as_ref().map_or_else(
                    || "Enter a query or edit the filters".into(),
                    |page| {
                        let count = if page.hits.is_empty() {
                            "No matching paths".into()
                        } else {
                            match page.hits.len() {
                                1 => "1 row".into(),
                                count => format!("{count} rows"),
                            }
                        };
                        format!(
                            "{count} | Page {} | Revision {}",
                            self.previous.len() + 1,
                            page.revision.0
                        )
                    },
                );
                (content, StyleRole::Muted)
            })
        };
        if status_row < header {
            line(
                frame,
                row(area, status_row),
                &escape_label(status.0.as_ref(), glyphs),
                style(status.1),
            );
        }
        if !body.is_empty() {
            if self.focus != Focus::Results {
                let guide = if self.focus == Focus::Filters {
                    "Separate filters with spaces.\ntype=file|directory|symlink|other  hidden=true\nmin-bytes=N  max-bytes=N  min-age=30d  max-age=2h\nsort=match|path|size|newest|oldest|type|category\ncategory=cache|build|large|temporary\nfield=name|path|either  case=sensitive|insensitive|platform  pattern=true"
                } else {
                    "Search matches substrings. Locate matches whole names and paths. Set pattern=true to use * and ?. Use Ctrl+Q to type a literal ?."
                };
                frame.render_widget(
                    Paragraph::new(guide)
                        .style(style(StyleRole::Muted))
                        .wrap(Wrap { trim: false }),
                    body,
                );
            } else if let Some(page) = &self.page {
                self.draw_page(frame, body, page, palette, glyphs);
            } else if !self.pending && self.message.is_none() {
                frame.render_widget(
                    Paragraph::new("Use / to edit the query. Press ? for shortcuts.")
                        .wrap(Wrap { trim: false }),
                    body,
                );
            }
        }
        if footer > 0 {
            let hint = if self.pending {
                format!(
                    "{} Help  {} Cancel",
                    key(Action::ToggleHelp),
                    key(Action::Escape)
                )
            } else if self.focus == Focus::Results {
                if area.width >= 60 {
                    format!(
                        "{} Help  {} Edit  {} Map  {}/{} Page  {} Exit",
                        key(Action::ToggleHelp),
                        key(Action::Filter),
                        key(Action::Activate),
                        key(Action::PageUp),
                        key(Action::PageDown),
                        key(Action::Escape)
                    )
                } else {
                    format!(
                        "{} Help  {} Edit  {} Map",
                        key(Action::ToggleHelp),
                        key(Action::Filter),
                        key(Action::Activate)
                    )
                }
            } else {
                format!(
                    "{} Help  {} Field  {} Run",
                    key(Action::ToggleHelp),
                    key(Action::FocusNext),
                    key(Action::Activate)
                )
            };
            frame.render_widget(
                Paragraph::new(hint.colorize_shortcuts(
                    &self.input,
                    context,
                    palette.shortcut_ratatui(),
                ))
                .style(style(StyleRole::Panel)),
                row(area, area.height - 1),
            );
        }
        self.help.set_key_style(palette.shortcut_ratatui());
        self.help.draw(
            area,
            frame.buffer_mut(),
            style(StyleRole::Panel),
            &self.input,
            context,
        );
    }

    fn draw_page(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        page: &Page,
        palette: TerminalPalette,
        glyphs: Glyphs,
    ) {
        let Some(selected) = page.hits.get(self.selection) else {
            return;
        };
        let style = |role| palette.ratatui(role);
        let (list, details) = if area.width >= 92 {
            let [list, detail] =
                Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
                    .areas(area);
            (list, detail)
        } else {
            let detail_height = area.height.saturating_sub(1).min(7).min(area.height / 2);
            let [list, detail] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(detail_height)])
                    .areas(area);
            (list, detail)
        };
        let start = self
            .selection
            .saturating_sub(usize::from(list.height.saturating_sub(1)));
        for (i, hit) in page
            .hits
            .iter()
            .enumerate()
            .skip(start)
            .take(list.height.into())
        {
            let active = i == self.selection;
            let marker = if active { '>' } else { ' ' };
            let path = escape_label(hit.indexed.entry.path.as_os_str(), glyphs);
            let bytes = query::bytes(hit.sizes().get(self.query.metric));
            let flag = if self
                .flags
                .iter()
                .any(|mark| mark.matches_hit(&hit.root, &hit.indexed.entry))
            {
                '*'
            } else {
                ' '
            };
            let prefix = format!("{marker}{flag} {bytes:>10}  ");
            let row_style = if active {
                style(StyleRole::Selection).add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                style(StyleRole::Text)
            };
            path_header(
                frame.buffer_mut(),
                row(list, (i - start) as u16),
                &prefix,
                &path,
                row_style,
            );
        }
        if !details.is_empty() {
            let entry = &selected.indexed.entry;
            let sizes = selected.sizes();
            let counts = if entry.kind == EntryKind::Directory {
                format!(
                    " | {} files, {} dirs",
                    entry.descendants.files, entry.descendants.directories
                )
            } else {
                String::new()
            };
            let content = format!(
                "{}{}\n{} B allocated | {} B apparent\n{}\n{}\nModified {}\nRoot {}\nAge reference {}",
                selected.kind(),
                counts,
                query::bytes(sizes.allocated),
                query::bytes(sizes.apparent),
                selected.reason(glyphs),
                selected.freshness(),
                query::time(selected.modified()),
                escape_label(selected.root.as_os_str(), glyphs),
                query::time(Some(page.reference_at)),
            );
            frame.render_widget(
                Paragraph::new(content)
                    .style(style(StyleRole::Panel))
                    .wrap(Wrap { trim: false }),
                details,
            );
        }
    }
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect {
        y: area.y.saturating_add(offset),
        height: u16::from(offset < area.height),
        ..area
    }
}

fn line(frame: &mut Frame<'_>, area: Rect, text: &str, style: ratatui::style::Style) {
    frame.render_widget(Paragraph::new(text.to_owned()).style(style), area);
}

fn field(
    frame: &mut Frame<'_>,
    area: Rect,
    label: &str,
    editor: &LineEditor,
    active: bool,
    style: ratatui::style::Style,
    glyphs: Glyphs,
) {
    let label = format!("{label} ");
    let before = escape_label(editor.text()[..editor.caret()].as_ref(), glyphs);
    let after = escape_label(editor.text()[editor.caret()..].as_ref(), glyphs);
    let available = usize::from(area.width).saturating_sub(label.len() + 1);
    let mut offset = 0;
    let mut width = before.width();
    if active {
        for grapheme in before.graphemes(true) {
            if width <= available {
                break;
            }
            width -= grapheme.width();
            offset += grapheme.len();
        }
    }
    line(
        frame,
        area,
        &format!("{label}{}{after}", &before[offset..]),
        style,
    );
    if active && label.len() + width < usize::from(area.width) {
        frame.set_cursor_position((area.x + (label.len() + width) as u16, area.y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        index::Index,
        map::TileId,
        palette::{ColorDepth, Theme},
        snapshot::ByteMetric,
        tui::MapState,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use std::{
        fs,
        ops::ControlFlow,
        time::{Duration, Instant},
    };

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn live_preview_change_discards_inflight_search_and_reloads() {
        struct Changing {
            generation: Arc<AtomicU64>,
            started: Sender<()>,
            release: std::sync::Mutex<Receiver<()>>,
        }
        impl Backend for Changing {
            fn changes(&self) -> Option<Arc<AtomicU64>> {
                Some(self.generation.clone())
            }
            fn page(
                &self,
                _: &Query,
                _: u32,
                _: Option<&str>,
                _: &dyn Fn() -> bool,
            ) -> Result<Page> {
                let generation = self.generation.load(Ordering::Acquire);
                if generation == 0 {
                    self.started.send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                }
                Ok(Page {
                    revision: Revision(generation),
                    reference_at: std::time::SystemTime::UNIX_EPOCH,
                    hits: Vec::new(),
                    next: None,
                })
            }
            fn jump(&self, _: &Hit, _: Revision, _: &dyn Fn() -> bool) -> Result<Snapshot> {
                unreachable!()
            }
        }
        let generation = Arc::new(AtomicU64::new(0));
        let (started, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut pane = SearchPane::open(
            Box::new(Changing {
                generation: generation.clone(),
                started,
                release: std::sync::Mutex::new(blocked),
            }),
            Query {
                view: View::List,
                text: Default::default(),
                scope: None,
                metric: ByteMetric::Apparent,
                filters: Filters::default(),
            },
            String::new(),
            10,
            false,
            false,
        )
        .unwrap();
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        generation.store(1, Ordering::Release);
        pane.poll().unwrap();
        assert!(pane.view.page.is_none());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while pane.view.page.is_none() {
            pane.poll().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(pane.view.page.as_ref().unwrap().revision, Revision(1));
    }

    #[test]
    fn live_preview_updates_do_not_starve_a_slow_query() {
        struct Slow {
            generation: Arc<AtomicU64>,
            invalidation: Arc<AtomicU64>,
            started: Sender<u64>,
            release: std::sync::Mutex<Receiver<()>>,
        }
        impl Backend for Slow {
            fn changes(&self) -> Option<Arc<AtomicU64>> {
                Some(self.generation.clone())
            }
            fn invalidations(&self) -> Option<Arc<AtomicU64>> {
                Some(self.invalidation.clone())
            }
            fn page(
                &self,
                _: &Query,
                _: u32,
                _: Option<&str>,
                _: &dyn Fn() -> bool,
            ) -> Result<Page> {
                let generation = self.generation.load(Ordering::Acquire);
                self.started.send(generation).unwrap();
                self.release.lock().unwrap().recv().unwrap();
                Ok(Page {
                    revision: Revision(generation),
                    reference_at: std::time::SystemTime::UNIX_EPOCH,
                    hits: Vec::new(),
                    next: None,
                })
            }
            fn jump(&self, _: &Hit, _: Revision, _: &dyn Fn() -> bool) -> Result<Snapshot> {
                unreachable!()
            }
        }
        let generation = Arc::new(AtomicU64::new(0));
        let invalidation = Arc::new(AtomicU64::new(0));
        let (started, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut pane = SearchPane::open(
            Box::new(Slow {
                generation: generation.clone(),
                invalidation,
                started,
                release: std::sync::Mutex::new(blocked),
            }),
            Query {
                view: View::List,
                text: Default::default(),
                scope: None,
                metric: ByteMetric::Apparent,
                filters: Filters::default(),
            },
            String::new(),
            10,
            false,
            false,
        )
        .unwrap();
        assert_eq!(waiting.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
        generation.store(1, Ordering::Release);
        pane.poll().unwrap();
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while pane.view.page.is_none() {
            pane.poll().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(pane.view.page.as_ref().unwrap().revision, Revision(0));
        assert_eq!(waiting.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        release.send(()).unwrap();
        while pane.view.page.as_ref().unwrap().revision != Revision(1) {
            pane.poll().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn live_map_requests_new_snapshot_and_reports_invalidation() {
        use crate::snapshot::LocalSnapshotProvider;
        struct MapSource {
            generation: Arc<AtomicU64>,
            invalidation: Arc<AtomicU64>,
            snapshot: Snapshot,
        }
        impl Backend for MapSource {
            fn changes(&self) -> Option<Arc<AtomicU64>> {
                Some(self.generation.clone())
            }
            fn invalidations(&self) -> Option<Arc<AtomicU64>> {
                Some(self.invalidation.clone())
            }
            fn page(
                &self,
                _: &Query,
                _: u32,
                _: Option<&str>,
                _: &dyn Fn() -> bool,
            ) -> Result<Page> {
                Ok(Page {
                    revision: Revision(self.generation.load(Ordering::Acquire)),
                    reference_at: std::time::SystemTime::UNIX_EPOCH,
                    hits: Vec::new(),
                    next: None,
                })
            }
            fn jump(&self, _: &Hit, _: Revision, _: &dyn Fn() -> bool) -> Result<Snapshot> {
                unreachable!()
            }
            fn live_snapshot(
                &self,
                _: &Path,
                _: &dyn Fn() -> bool,
            ) -> Result<(Revision, Snapshot)> {
                Ok((
                    Revision(self.generation.load(Ordering::Acquire)),
                    self.snapshot.clone(),
                ))
            }
        }
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"data").unwrap();
        let snapshot = crate::scan::NativeSnapshotProvider
            .open(temp.path())
            .unwrap();
        let root = snapshot.root().path.clone();
        let generation = Arc::new(AtomicU64::new(0));
        let invalidation = Arc::new(AtomicU64::new(0));
        let mut pane = SearchPane::open(
            Box::new(MapSource {
                generation: generation.clone(),
                invalidation: invalidation.clone(),
                snapshot,
            }),
            Query {
                view: View::List,
                text: Default::default(),
                scope: Some(root.clone()),
                metric: ByteMetric::Apparent,
                filters: Filters::default(),
            },
            String::new(),
            10,
            false,
            false,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while pane.view.pending {
            pane.poll().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        pane.map_root = Some(root.clone());
        pane.set_map_visible(true);
        generation.store(1, Ordering::Release);
        let update = loop {
            pane.poll().unwrap();
            if let Some(update) = pane.take_live_map() {
                break update;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(update.0, Revision(1));
        assert!(update.1.entries().any(|entry| entry.path.ends_with("file")));
        invalidation.store(1, Ordering::Release);
        generation.store(2, Ordering::Release);
        pane.poll().unwrap();
        assert_eq!(pane.take_map_invalidation(), Some(root));
    }

    #[test]
    fn gap_suspends_stale_results_but_preserves_editor_caret_and_help() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("index.sqlite");
        let _index = Index::open(&database).unwrap();
        let query = Query {
            view: View::Search,
            text: "".into(),
            scope: None,
            metric: ByteMetric::Apparent,
            filters: Filters::default(),
        };
        let mut pane = SearchPane::open(
            Box::new(query::Local(database.clone())),
            query,
            String::new(),
            10,
            false,
            true,
        )
        .unwrap();
        pane.event(&Event::Paste("draft".into()));
        pane.event(&key(KeyCode::Left));
        let caret = pane.view.text.caret();
        pane.event(&key(KeyCode::Char('?')));
        assert!(pane.view.help.is_open());
        pane.suspend_index();
        assert!(pane.view.help.is_open());
        assert_eq!(pane.view.text.text(), "draft");
        assert_eq!(pane.view.text.caret(), caret);
        assert!(pane.view.page.is_none());
        pane.event(&key(KeyCode::Esc));
        pane.event(&key(KeyCode::Enter));
        assert!(
            !pane.view.pending,
            "a stale backend must not receive a new query"
        );
        pane.rebind_index(Box::new(query::Local(database)), temp.path().to_owned())
            .unwrap();
        assert_eq!(pane.view.text.text(), "draft");
        assert_eq!(pane.view.text.caret(), caret);
        assert!(!pane.view.scope_blocked);
    }

    fn wait(worker: &Worker) -> Reply {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((reply, _, _)) = worker.reply().unwrap() {
                return reply;
            }
            assert!(Instant::now() < deadline, "query worker did not reply");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn render(search: &mut Search, width: u16, height: u16, theme: Theme) -> String {
        let palette = TerminalPalette {
            theme,
            depth: ColorDepth::TrueColor,
        };
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| search.draw_in(frame, frame.area(), palette, Glyphs::Utf8))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn pending_query_animates_shared_loading_progress_and_stops_on_cancel() {
        let mut search = Search::new(
            Query {
                view: View::Search,
                text: "report".into(),
                scope: None,
                metric: ByteMetric::Apparent,
                filters: Filters::default(),
            },
            String::new(),
            10,
            false,
        );
        search.pending = true;
        search.loading.update(LoadingKind::RemoteIndex, 0, None);
        let now = Instant::now();
        search.next_loading_frame = now;
        let first = render(&mut search, 80, 12, Theme::Dark);
        assert!(first.contains("Loading index from server 0/?"), "{first}");
        assert!(search.animate_loading(now));
        let second = render(&mut search, 80, 12, Theme::Dark);
        assert_ne!(first, second);
        let narrow = render(&mut search, 24, 12, Theme::Dark);
        assert!(narrow.contains("Loading 0/?"), "{narrow}");
        search.pending = false;
        search.source_active = true;
        search.loading.update(LoadingKind::Files, 12, None);
        assert!(render(&mut search, 80, 12, Theme::Dark).contains("Scanning files 12/?"));
        assert!(!search.animate_loading(now + Duration::from_millis(99)));
        assert!(search.animate_loading(now + Duration::from_millis(100)));
        search.cancelled = true;
        search.message = Some(("Cancelling…".into(), StyleRole::Warning));
        assert!(!search.animate_loading(now + Duration::from_secs(1)));
        assert!(render(&mut search, 80, 12, Theme::Dark).contains("Cancelling"));
    }

    #[test]
    fn interactive_edit_page_help_and_map_jump_use_the_committed_index() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap().join("root");
        let sub = root.join("reports");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("01-report"), b"first").unwrap();
        fs::write(sub.join("02-report"), b"second").unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();

        let worker = Worker::start(Box::new(query::Local(database))).unwrap();
        let mut search = Search::new(
            Query {
                view: View::Search,
                text: "".into(),
                scope: None,
                metric: ByteMetric::Apparent,
                filters: Filters::parse("type=file").unwrap(),
            },
            "type=file".into(),
            1,
            false,
        );
        search.event(&key(KeyCode::Char('/')), &worker);
        search.event(&Event::Paste("report".into()), &worker);
        search.event(&key(KeyCode::Char('?')), &worker);
        assert!(search.help.is_open());
        search.event(&Event::Paste("discard this paste".into()), &worker);
        search.event(&key(KeyCode::Esc), &worker);
        assert_eq!(search.text.text(), "report");
        search.event(&key(KeyCode::Enter), &worker);
        assert!(search.receive(wait(&worker)).is_none());
        let wide = render(&mut search, 120, 30, Theme::Dark);
        assert!(
            wide.contains("01-report") && wide.contains("5 B apparent"),
            "{wide}"
        );
        let narrow = render(&mut search, 38, 10, Theme::Light);
        assert!(
            narrow.contains("Page 1") && narrow.contains("Enter Map"),
            "{narrow}"
        );

        search.event(&key(KeyCode::PageDown), &worker);
        assert!(search.receive(wait(&worker)).is_none());
        assert_eq!(search.previous.len(), 1);
        search.event(&key(KeyCode::Enter), &worker);
        let (_, _, id, snapshot) = search.receive(wait(&worker)).unwrap();
        let mut map = MapState::new(&snapshot);
        map.jump(&snapshot, id);
        assert_eq!(map.selection(), Some(TileId::Entry(id)));
        assert_eq!(snapshot.entry(id).unwrap().path, sub.join("02-report"));
        assert_eq!(snapshot.entry(map.root()).unwrap().path, sub);
        assert_eq!(search.previous.len(), 1);
        assert_eq!(search.selection, 0);

        search.event(&key(KeyCode::PageUp), &worker);
        search.receive(wait(&worker));
        assert!(search.previous.is_empty());
    }
}
