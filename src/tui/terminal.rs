use std::{
    io::{self, IsTerminal},
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(unix)]
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, DisableMouseCapture, EnableMouseCapture, Event},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};

use super::{
    FrameError, FrameSource, MapApp, Options, Outcome, config::ConfigView, widgets::MapSnapshot,
};
use crate::{
    config::{Config, Scope},
    operation_metrics::{Count, Distribution, measured},
    palette::TerminalPalette,
    snapshot::Snapshot,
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
        true,
    )
}

fn run_app(
    snapshots: Vec<MapSnapshot<'_>>,
    options: Options,
    renderer: impl FrameSource,
    vim: bool,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    local_scan: bool,
) -> Result<(), FrameError> {
    with_terminal("the disk map", "map", options.mouse, |terminal| {
        let mut app = MapApp::new_roots(snapshots, options, renderer)
            .ok_or("the disk map needs at least one root")?;
        app.set_vim(vim);
        app.set_config_available(configuration.is_some());
        app.local_roots = local_scan;
        app.tree.native = local_scan && app.snapshot.archive().is_none();
        event_loop(terminal, app, configuration, vim)
    })
}

pub(super) fn with_terminal(
    view: &str,
    pane: &'static str,
    mouse: bool,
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
            session.enter(mouse)?;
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
    mut app: MapApp<'_, impl FrameSource>,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    vim: bool,
) -> Result<(), FrameError> {
    let size = terminal.size()?;
    let mut area = Rect::new(0, 0, size.width, size.height);
    let mut aspect = cell_aspect(area.width, area.height);
    let mut dirty = true;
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
        }
        let timeout = if dirty {
            Some(next_draw.saturating_duration_since(Instant::now()))
        } else if app.tree.cleanup_pending() {
            Some(FRAME_INTERVAL)
        } else {
            None
        };
        if let Some(timeout) = timeout
            && !event::poll(timeout)?
        {
            continue;
        }
        let event = event::read()?;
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
            continue;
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
            Outcome::Quit => return Ok(()),
        }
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
    raw: bool,
    screen: bool,
    mouse: bool,
    #[cfg(unix)]
    paste: bool,
}

impl Session {
    fn enter(&mut self, mouse: bool) -> io::Result<()> {
        terminal::enable_raw_mode()?;
        self.raw = true;
        self.screen = true;
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        #[cfg(unix)]
        {
            self.paste = true;
            execute!(io::stdout(), EnableBracketedPaste)?;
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
        if std::mem::take(&mut self.paste) {
            result = result.and(execute!(io::stdout(), DisableBracketedPaste));
        }
        if std::mem::take(&mut self.screen) {
            result = result.and(execute!(io::stdout(), LeaveAlternateScreen));
            result = result.and(execute!(io::stdout(), Show));
        }
        if std::mem::take(&mut self.raw) {
            result = result.and(terminal::disable_raw_mode());
        }
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
