use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use crossterm::event::{self, Event};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::Modifier,
    widgets::{Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    index::Revision,
    map::{Glyphs, StyleRole, escape_label},
    palette::TerminalPalette,
    query::{self, Backend, Filters, Hit, Page, Query, View},
    snapshot::{EntryId, EntryKind, Snapshot},
    telemetry::{self, Context as TraceContext},
};

use super::{
    Direction, FrameError, MapApp, MapState, Options, Outcome, TerminalMapSource,
    input::{Action, Context, Input, LineEditor, ShortcutHelp},
    terminal::{cell_aspect, enter_pane, event_kind, input, render, with_terminal},
    widgets::path_header,
};

const POLL: Duration = Duration::from_millis(24);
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
    if query.text.to_str().is_none() {
        return Err(
            "interactive query text must be Unicode; use a pattern for native names".into(),
        );
    }
    with_terminal("indexed search", "search", options.mouse, |terminal| {
        let worker = Worker::start(backend)?;
        let mut view = Search::new(query, filter_text, limit, vim);
        let mut maps = HashMap::new();
        if view.query.view == View::Locate && view.query.text.is_empty() {
            view.focus = Focus::Text;
        } else {
            view.submit(&worker, None, false);
        }
        loop {
            if let Some(reply) = worker.reply()?
                && let Some((root, revision, id, snapshot)) = view.receive(reply)
            {
                let state = maps
                    .remove(&root)
                    .and_then(|(previous, state)| (previous == revision).then_some(state));
                enter_pane("search_map");
                let state = map(terminal, &snapshot, id, state, options, palette, vim)?;
                enter_pane("search");
                maps.insert(root, (revision, state));
            }
            render("search", || {
                terminal.draw(|frame| view.draw(frame, palette, options.glyphs))
            })?;
            if view.pending && !event::poll(POLL)? {
                continue;
            }
            let event = event::read()?;
            if input("search", event_kind(&event), || view.event(&event, &worker)) {
                return Ok(());
            }
        }
    })
}

enum Request {
    Page(Query, u32, Option<String>),
    Jump(Box<Hit>, Revision),
}

enum Reply {
    Page(Result<Page>),
    Jump(Result<(PathBuf, Revision, EntryId, Snapshot)>),
}

struct Worker {
    jobs: Option<Sender<(Request, TraceContext)>>,
    results: Receiver<Reply>,
    cancelled: Arc<AtomicBool>,
}

impl Worker {
    fn start(backend: Box<dyn Backend>) -> io::Result<Self> {
        let (jobs, next) = mpsc::channel::<(Request, TraceContext)>();
        let (done, results) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        thread::Builder::new()
            .name("zdirstat-query".into())
            .spawn(move || {
                let cancelled = || stop.load(Ordering::Relaxed);
                while let Ok((job, context)) = next.recv() {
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
                    };
                    if done.send(reply).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            cancelled,
        })
    }

    fn submit(&self, command: Request) -> io::Result<()> {
        self.cancelled.store(false, Ordering::Relaxed);
        self.jobs
            .as_ref()
            .expect("the search worker is open until drop")
            .send((command, TraceContext::current()))
            .map_err(io::Error::other)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn reply(&self) -> io::Result<Option<Reply>> {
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
    cancelled: bool,
    selection: usize,
    message: Option<(String, StyleRole)>,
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
            cancelled: false,
            selection: 0,
            message: None,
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
        if self.pending {
            return;
        }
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
                self.cancelled = false;
                self.message = Some((format!("{label}…"), StyleRole::Focus));
            }
            Err(error) => self.message = Some((error.to_string(), StyleRole::Error)),
        }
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
            Reply::Page(Err(error)) | Reply::Jump(Err(error)) => error,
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

    fn draw(&mut self, frame: &mut Frame<'_>, palette: TerminalPalette, glyphs: Glyphs) {
        let area = frame.area();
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

        let status = self.message.clone().unwrap_or_else(|| {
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
        });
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
            line(
                frame,
                row(area, area.height - 1),
                &hint,
                style(StyleRole::Panel),
            );
        }
        self.help.set_key_style(style(StyleRole::Focus));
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
            let prefix = format!("{marker} {bytes:>10}  ");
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

fn map(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    snapshot: &Snapshot,
    target: EntryId,
    previous: Option<MapState>,
    options: Options,
    palette: TerminalPalette,
    vim: bool,
) -> std::result::Result<MapState, FrameError> {
    let mut app = MapApp::new(snapshot, options, TerminalMapSource::new(palette));
    app.set_vim(vim);
    if let Some(state) = previous {
        app.state = state;
    }
    app.state.jump(snapshot, target);
    loop {
        let size = terminal.size()?;
        let aspect = cell_aspect(size.width, size.height);
        let drawn = render("search_map", || {
            terminal.try_draw(|frame| app.draw(frame, aspect).map_err(io::Error::other))
        })?;
        let area = drawn.area;
        loop {
            let event = event::read()?;
            match input("search_map", event_kind(&event), || {
                app.event(event, area, aspect)
            })? {
                Outcome::Quit => return Ok(app.state),
                Outcome::Redraw => break,
                Outcome::Wait | Outcome::Config => {}
            }
        }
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
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use std::{fs, ops::ControlFlow, time::Instant};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn wait(worker: &Worker) -> Reply {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(reply) = worker.reply().unwrap() {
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
            .draw(|frame| search.draw(frame, palette, Glyphs::Utf8))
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
