mod input;

use input::MapInput;

use std::{
    io::{self, IsTerminal},
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(unix)]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
};
use crossterm::{
    cursor::{Hide, Show},
    event::{DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};

use super::{
    FrameError, FrameSource, MapApp, Options, Outcome, TerminalMapSource, config::ConfigView,
    widgets::MapSnapshot,
};
use crate::{
    api::{DirectoryPage, DirectoryRequest, Error as ApiError},
    appearance::Appearance,
    config::{Config, Scope},
    operation_metrics::{Count, Distribution, measured},
    palette::TerminalPalette,
    snapshot::{ByteAttribution, EntryId, IndexedAge, Snapshot, SnapshotTimes},
    telemetry::{self, KeyValue},
};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);
static FRAMES: Count = Count::new("zdirstat.tui.frames", "{frame}");
static RENDER_TIME: Distribution = Distribution::seconds("zdirstat.tui.render.duration");
static INPUT: Count = Count::new("zdirstat.tui.input.events", "{event}");
static INPUT_TIME: Distribution = Distribution::seconds("zdirstat.tui.input.duration");
static COALESCED: Count = Count::new("zdirstat.tui.frames.coalesced", "{frame}");
static PANES: Count = Count::new("zdirstat.tui.panes", "{transition}");

pub(super) fn render<T, E>(
    pane: &'static str,
    draw: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if !telemetry::enabled() {
        return draw();
    }
    let started = Instant::now();
    let result = draw();
    let labels = [
        KeyValue::new("tui.pane", pane),
        KeyValue::new(
            "operation.outcome",
            if result.is_ok() { "success" } else { "error" },
        ),
    ];
    FRAMES.add(1, &labels);
    RENDER_TIME.record(started.elapsed().as_secs_f64(), &labels);
    result
}

pub(super) fn event_kind(event: &Event) -> &'static str {
    match event {
        Event::Key(_) => "key",
        Event::Mouse(_) => "mouse",
        Event::Resize(..) => "resize",
        Event::Paste(_) => "paste",
        Event::FocusGained | Event::FocusLost => "focus",
    }
}

pub(super) fn input<T>(pane: &'static str, kind: &'static str, handle: impl FnOnce() -> T) -> T {
    if !telemetry::enabled() {
        return handle();
    }
    let started = Instant::now();
    let result = handle();
    let labels = [
        KeyValue::new("tui.pane", pane),
        KeyValue::new("tui.event", kind),
    ];
    INPUT.add(1, &labels);
    INPUT_TIME.record(started.elapsed().as_secs_f64(), &labels);
    result
}

pub(super) fn enter_pane(pane: &'static str) {
    PANES.add(1, &[KeyValue::new("tui.pane", pane)]);
}

fn invalidate(dirty: &mut bool, pane: &'static str) {
    if *dirty {
        COALESCED.add(1, &[KeyValue::new("tui.pane", pane)]);
    }
    *dirty = true;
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
    options: Options,
    renderer: impl FrameSource,
    vim: bool,
) -> Result<(), FrameError> {
    run_app(
        vec![MapSnapshot::Borrowed(snapshot)],
        options,
        renderer,
        vim,
        None,
        false,
        false,
    )
}

/// Open a snapshot and enable the Config route with the launch settings.
/// Use this route for snapshots supplied by an index or remote service.
pub fn run_configured(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    run_roots_configured(
        std::slice::from_ref(snapshot),
        options,
        renderer,
        config,
        scope,
        palette,
    )
}

pub fn run_roots_configured(
    snapshots: &[Snapshot],
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    let vim = config.open(scope.clone())?.vim_bindings()?;
    run_app(
        snapshots.iter().map(MapSnapshot::Borrowed).collect(),
        options,
        renderer,
        vim,
        Some((config, scope, palette)),
        false,
        false,
    )
}

/// Open the configured TUI with cleanup available for a locally scanned tree.
pub fn run_local_configured(
    snapshot: Snapshot,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    run_local_roots_configured(vec![snapshot], options, renderer, config, scope, palette)
}

pub fn run_local_roots_configured(
    snapshots: Vec<Snapshot>,
    options: Options,
    renderer: impl FrameSource,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    let vim = config.open(scope.clone())?.vim_bindings()?;
    run_app(
        snapshots
            .into_iter()
            .map(|snapshot| MapSnapshot::Shared(Arc::new(snapshot)))
            .collect(),
        options,
        renderer,
        vim,
        Some((config, scope, palette)),
        false,
        true,
    )
}

/// Open the production map, resolving appearance before Windows native input, or
/// alongside the sole Unix input reader.
pub fn run_map_configured(
    snapshots: Vec<Snapshot>,
    options: Options,
    config: Config,
    scope: Scope,
    appearance: Appearance,
) -> Result<(), FrameError> {
    let vim = config.open(scope.clone())?.vim_bindings()?;
    #[cfg(windows)]
    let appearance = Appearance {
        theme: Some(appearance.resolve_cli()),
        ..appearance
    };
    let palette = appearance.palette(&io::stdout());
    let options = Options {
        theme: super::Theme::from(palette.theme),
        ..options
    };
    run_app(
        snapshots
            .into_iter()
            .map(|snapshot| MapSnapshot::Shared(Arc::new(snapshot)))
            .collect(),
        options,
        TerminalMapSource::new(palette),
        vim,
        Some((config, scope, palette)),
        appearance.eligible(),
        true,
    )
}

fn run_app(
    snapshots: Vec<MapSnapshot<'_>>,
    options: Options,
    renderer: impl FrameSource,
    vim: bool,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    automatic: bool,
    local_scan: bool,
) -> Result<(), FrameError> {
    with_session(
        "the disk map",
        "map",
        options.mouse,
        automatic,
        |terminal| {
            let mut input = MapInput::new(automatic)?;
            let mut app = MapApp::new_roots(snapshots, options, renderer)
                .ok_or("the disk map needs at least one root")?;
            app.set_vim(vim);
            app.set_config_available(configuration.is_some());
            app.local_roots = local_scan;
            app.tree.native = local_scan && app.snapshot.archive().is_none();
            let result = event_loop(terminal, &mut input, app, configuration, vim, None);
            result.and(input.finish().map_err(Into::into)).map(|_| ())
        },
    )
}

/// Browse a single page of the indexed directory map at a time.
pub fn run_indexed_directory(
    root: std::path::PathBuf,
    page: DirectoryPage,
    options: Options,
    config: Config,
    scope: Scope,
    palette: TerminalPalette,
    fetch: impl FnMut(&DirectoryRequest) -> Result<DirectoryPage, ApiError>,
) -> Result<(), FrameError> {
    run_indexed_directory_inner(root, page, options, config, scope, palette, false, fetch)
}

/// Browse an indexed map using the same automatic appearance policy as the local map.
pub fn run_indexed_directory_appearance(
    root: std::path::PathBuf,
    page: DirectoryPage,
    options: Options,
    config: Config,
    scope: Scope,
    appearance: Appearance,
    fetch: impl FnMut(&DirectoryRequest) -> Result<DirectoryPage, ApiError>,
) -> Result<(), FrameError> {
    #[cfg(windows)]
    let appearance = Appearance {
        theme: Some(appearance.resolve_cli()),
        ..appearance
    };
    let palette = appearance.palette(&io::stdout());
    run_indexed_directory_inner(
        root,
        page,
        options,
        config,
        scope,
        palette,
        appearance.eligible(),
        fetch,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_indexed_directory_inner(
    root: std::path::PathBuf,
    mut page: DirectoryPage,
    options: Options,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    automatic: bool,
    mut fetch: impl FnMut(&DirectoryRequest) -> Result<DirectoryPage, ApiError>,
) -> Result<(), FrameError> {
    with_session(
        "the indexed disk map",
        "map",
        options.mouse,
        automatic,
        |terminal| {
            let mut input = MapInput::new(automatic)?;
            let result = (|| -> Result<(), FrameError> {
                loop {
                    let edges = PageEdges {
                        root: page.directory.entry.id,
                        parent: page.directory.entry.parent,
                        next: page.next,
                        previous: page.previous,
                    };
                    let watermark = page.watermark;
                    let snapshot = directory_projection(page)?;
                    let vim = config.open(scope.clone())?.vim_bindings()?;
                    let page_options = Options {
                        theme: super::Theme::from(palette.theme),
                        ..options
                    };
                    let mut app = MapApp::new(
                        &snapshot,
                        page_options,
                        super::TerminalMapSource::new(palette),
                    );
                    app.set_vim(vim);
                    app.set_config_available(true);
                    app.mark_indexed_page();
                    let movement = event_loop(
                        terminal,
                        &mut input,
                        app,
                        Some((config.clone(), scope.clone(), palette)),
                        vim,
                        Some(edges),
                    )?;
                    if let Some(theme) = input.theme() {
                        palette.theme = theme;
                    }
                    let (directory, after, before) = match movement {
                        MapExit::Quit => return Ok(()),
                        MapExit::Directory(id) => (id, None, None),
                        MapExit::Next(cursor) => (edges.root, Some(cursor), None),
                        MapExit::Previous(cursor) => (edges.root, None, Some(cursor)),
                    };
                    let mut request = DirectoryRequest {
                        root: root.clone(),
                        directory: Some(directory),
                        after,
                        before,
                        limit: INDEXED_MAP_PAGE_SIZE,
                        watermark: Some(watermark),
                    };
                    page = match fetch(&request) {
                        Err(error) if error.watermark_changed() => {
                            request.watermark = None;
                            request.after = None;
                            request.before = None;
                            fetch(&request)?
                        }
                        result => result?,
                    };
                }
            })();
            result.and(input.finish().map_err(Into::into))
        },
    )
}

pub const INDEXED_MAP_PAGE_SIZE: u32 = 256;

fn directory_projection(mut page: DirectoryPage) -> Result<Snapshot, FrameError> {
    page.directory.entry.parent = None;
    let id = page.directory.entry.id;
    let reference = page.reference_at;
    let children = std::iter::once(page.directory).chain(page.children);
    let mut ages = Vec::new();
    let entries = children.map(|indexed| {
        if indexed.entry.kind == crate::snapshot::EntryKind::Directory {
            ages.push((
                indexed.entry.id,
                IndexedAge {
                    modified: indexed.newest_file_mtime,
                    created: indexed.earliest_file_birth,
                },
            ));
        }
        indexed.entry
    });
    Ok(Snapshot::new(
        id,
        entries,
        SnapshotTimes {
            started_at: reference,
            finished_at: reference,
            reference_at: reference,
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )?
    .with_indexed_ages(ages))
}

#[derive(Clone, Copy)]
struct PageEdges {
    root: EntryId,
    parent: Option<EntryId>,
    next: Option<EntryId>,
    previous: Option<EntryId>,
}

enum MapExit {
    Quit,
    Directory(EntryId),
    Next(EntryId),
    Previous(EntryId),
}

pub(super) fn with_terminal(
    view: &str,
    pane: &'static str,
    mouse: bool,
    run: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), FrameError>,
) -> Result<(), FrameError> {
    with_session(view, pane, mouse, false, run)
}

fn with_session(
    view: &str,
    pane: &'static str,
    mouse: bool,
    report_focus: bool,
    run: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), FrameError>,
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
            let mut session = Session::default();
            session.enter(mouse, report_focus)?;
            Ok((session, Terminal::new(CrosstermBackend::new(io::stdout()))?))
        })?;
        enter_pane(pane);
        let result = run(&mut terminal);
        let restored = session.restore();
        result.and(restored.map_err(Into::into))
    })();
    drop(attached);
    operation.finish_result(&result);
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    reader: &mut MapInput,
    mut app: MapApp<'_, impl FrameSource>,
    mut configuration: Option<(Config, Scope, TerminalPalette)>,
    vim: bool,
    edges: Option<PageEdges>,
) -> Result<MapExit, FrameError> {
    let size = terminal.size()?;
    let mut area = Rect::new(0, 0, size.width, size.height);
    let mut aspect = cell_aspect(area.width, area.height);
    let mut dirty = true;
    let mut requested = true;
    let mut next_draw = Instant::now();
    let mut config_view = None::<ConfigView>;
    let mut config_open = false;
    loop {
        dirty |= app.poll_tree_cleanup();
        let now = Instant::now();
        let pane = if config_open { "config" } else { "map" };
        if dirty && now >= next_draw {
            render(pane, || {
                terminal.try_draw(|frame| {
                    let current = frame.area();
                    if current != area {
                        area = current;
                        aspect = cell_aspect(area.width, area.height);
                    }
                    if let Some(view) = config_view.as_mut().filter(|_| config_open) {
                        view.draw(frame);
                        Ok(())
                    } else {
                        app.draw(frame, aspect).map_err(io::Error::other)
                    }
                })
            })?;
            dirty = false;
            next_draw = now + FRAME_INTERVAL;
            if std::mem::take(&mut requested) {
                reader.request()?;
            }
        }
        let deadline = if app.tree.cleanup_pending() {
            let poll = Instant::now() + FRAME_INTERVAL;
            Some(if dirty { next_draw.min(poll) } else { poll })
        } else {
            dirty.then_some(next_draw)
        };
        let (event, theme) = reader.read(deadline)?;
        if let Some(theme) = theme {
            app.set_theme(theme);
            if let Some((_, _, palette)) = configuration.as_mut() {
                palette.theme = theme;
            }
            if let Some(view) = config_view.as_mut() {
                view.set_theme(theme);
            }
            dirty = true;
        }
        let Some(event) = event else { continue };
        if event == Event::FocusGained {
            reader.request()?;
        }
        let kind = event_kind(&event);
        if let Event::Resize(width, height) = event {
            area = Rect::new(0, 0, width, height);
            aspect = cell_aspect(width, height);
        }
        if let Some(view) = config_view.as_mut().filter(|_| config_open) {
            match input(pane, kind, || view.event(event)) {
                Outcome::Quit => {
                    config_open = false;
                    app.reset_input();
                    enter_pane("map");
                    invalidate(&mut dirty, "map");
                }
                Outcome::Redraw => invalidate(&mut dirty, pane),
                _ => {}
            }
            app.set_vim(view.vim());
            requested |= dirty;
            continue;
        }
        if let Some(edges) = edges
            && app.panels.focus() == super::panels::Pane::Map
            && !app.help.is_open()
            && app.overlay.is_none()
            && app.list.is_none()
            && let Event::Key(key) = &event
            && key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
        {
            let movement = match key.code {
                KeyCode::Backspace => edges.parent.map(MapExit::Directory),
                KeyCode::PageDown => edges.next.map(MapExit::Next),
                KeyCode::PageUp => edges.previous.map(MapExit::Previous),
                _ => None,
            };
            if let Some(movement) = movement {
                return Ok(movement);
            }
        }
        match input(pane, kind, || app.event(event, area, aspect))? {
            Outcome::Wait => {}
            Outcome::Config => {
                if let Some((settings, scope, palette)) = &configuration {
                    config_view.get_or_insert_with(|| {
                        ConfigView::new(settings.clone(), scope.clone(), vim, *palette)
                    });
                    config_open = true;
                    app.reset_input();
                    enter_pane("config");
                    invalidate(&mut dirty, "config");
                }
            }
            Outcome::Redraw => invalidate(&mut dirty, pane),
            Outcome::Quit => return Ok(MapExit::Quit),
        }
        if let Some(edges) = edges
            && app.state.root() != edges.root
        {
            return Ok(MapExit::Directory(app.state.root()));
        }
        requested |= dirty;
    }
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
    #[cfg(unix)]
    raw: bool,
    #[cfg(windows)]
    console: Option<super::console_modes::ConsoleModes>,
    screen: bool,
    mouse: bool,
    #[cfg(unix)]
    paste: bool,
    #[cfg(unix)]
    focus: bool,
}

impl Session {
    fn enter(&mut self, mouse: bool, _report_focus: bool) -> io::Result<()> {
        #[cfg(windows)]
        {
            self.console = Some(super::console_modes::ConsoleModes::capture()?);
        }
        terminal::enable_raw_mode()?;
        #[cfg(unix)]
        {
            self.raw = true;
        }
        self.screen = true;
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        #[cfg(unix)]
        {
            self.paste = true;
            execute!(io::stdout(), EnableBracketedPaste)?;
            if _report_focus {
                self.focus = true;
                execute!(io::stdout(), EnableFocusChange)?;
            }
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
        if std::mem::take(&mut self.paste) {
            result = result.and(execute!(io::stdout(), DisableBracketedPaste));
        }
        if std::mem::take(&mut self.screen) {
            result = result.and(execute!(io::stdout(), LeaveAlternateScreen));
            result = result.and(execute!(io::stdout(), Show));
        }
        #[cfg(unix)]
        if std::mem::take(&mut self.raw) {
            result = result.and(terminal::disable_raw_mode());
        }
        #[cfg(windows)]
        if let Some(console) = self.console.take() {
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
mod indexed_page_tests {
    use super::*;
    use crate::{index::Index, map::ModificationBytes, snapshot::ByteMetric};

    #[test]
    fn projected_page_keeps_the_directory_rollup_without_loading_omitted_children() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("first"), b"x").unwrap();
        std::fs::write(root.join("second"), b"xx").unwrap();
        let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();
        let read = index.read().unwrap();
        let directory = read.by_path(&root, &root).unwrap().unwrap();
        let id = directory.entry.id;
        let children = read.children_after(&root, id, None, 1).unwrap();
        let page = DirectoryPage {
            watermark: read.watermark(),
            reference_at: read.root_reference(&root).unwrap().unwrap(),
            next: Some(children[0].entry.id),
            previous: None,
            directory,
            children,
        };
        let snapshot = directory_projection(page).unwrap();
        assert_eq!(snapshot.children(id).len(), 1);
        assert_eq!(snapshot.root().descendants.files, 2);
        assert!(snapshot.indexed_age(id).unwrap().modified.is_some());
        assert_eq!(
            ModificationBytes::for_directory(&snapshot, id, ByteMetric::Apparent),
            None
        );
    }
}
