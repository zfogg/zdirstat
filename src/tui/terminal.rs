mod input;

use input::MapInput;

use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

#[cfg(unix)]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
};
use crossterm::{
    cursor::{Hide, Show},
    event::{DisableMouseCapture, EnableMouseCapture, Event},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};

use super::{
    FrameError, FrameSource, MapApp, Options, Outcome, TerminalMapSource, config::ConfigView,
};
use crate::{
    appearance::Appearance,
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
        std::slice::from_ref(snapshot),
        options,
        renderer,
        vim,
        None,
        false,
    )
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
        snapshots,
        options,
        renderer,
        vim,
        Some((config, scope, palette)),
        false,
    )
}

/// Open the production map, resolving appearance before Windows native input, or
/// alongside the sole Unix input reader.
pub fn run_map_configured(
    snapshots: &[Snapshot],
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
        snapshots,
        options,
        TerminalMapSource::new(palette),
        vim,
        Some((config, scope, palette)),
        appearance.eligible(),
    )
}

fn run_app(
    snapshots: &[Snapshot],
    options: Options,
    renderer: impl FrameSource,
    vim: bool,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    automatic: bool,
) -> Result<(), FrameError> {
    with_session(
        "the disk map",
        "map",
        options.mouse,
        automatic,
        |terminal| {
            let mut input = MapInput::new(automatic)?;
            let mut app = MapApp::from_roots(snapshots, options, renderer)
                .ok_or("the disk map needs at least one root")?;
            app.set_vim(vim);
            app.set_config_available(configuration.is_some());
            let result = event_loop(terminal, &mut input, app, configuration, vim);
            result.and(input.finish().map_err(Into::into))
        },
    )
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
) -> Result<(), FrameError> {
    let size = terminal.size()?;
    let mut area = Rect::new(0, 0, size.width, size.height);
    let mut aspect = cell_aspect(area.width, area.height);
    let mut dirty = true;
    let mut requested = true;
    let mut next_draw = Instant::now();
    let mut config_view = None::<ConfigView>;
    let mut config_open = false;
    loop {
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
        let (event, theme) = reader.read(dirty.then_some(next_draw))?;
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
