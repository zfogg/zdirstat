use std::{
    io::{self, IsTerminal},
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

use super::{FrameError, FrameSource, MapApp, Options, Outcome, config::ConfigView};
use crate::{
    config::{Config, Scope},
    palette::TerminalPalette,
    snapshot::Snapshot,
};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);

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
    run_app(std::slice::from_ref(snapshot), options, renderer, vim, None)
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
    )
}

fn run_app(
    snapshots: &[Snapshot],
    options: Options,
    renderer: impl FrameSource,
    vim: bool,
    configuration: Option<(Config, Scope, TerminalPalette)>,
) -> Result<(), FrameError> {
    with_terminal("the disk map", options.mouse, |terminal| {
        let mut app = MapApp::from_roots(snapshots, options, renderer)
            .ok_or("the disk map needs at least one root")?;
        app.set_vim(vim);
        app.set_config_available(configuration.is_some());
        event_loop(terminal, app, configuration, vim)
    })
}

pub(super) fn with_terminal(
    view: &str,
    mouse: bool,
    run: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), FrameError>,
) -> Result<(), FrameError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(format!("{view} requires an interactive terminal")).into());
    }
    let mut session = Session::default();
    session.enter(mouse)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = run(&mut terminal);
    let restored = session.restore();
    result.and(restored.map_err(Into::into))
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
        let now = Instant::now();
        if dirty && now >= next_draw {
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
            })?;
            dirty = false;
            next_draw = now + FRAME_INTERVAL;
        }
        if dirty && !event::poll(next_draw.saturating_duration_since(Instant::now()))? {
            continue;
        }
        let event = event::read()?;
        if let Event::Resize(width, height) = event {
            area = Rect::new(0, 0, width, height);
            aspect = cell_aspect(width, height);
        }
        if let Some(view) = config_view.as_mut().filter(|_| config_open) {
            match view.event(event) {
                Outcome::Quit => {
                    config_open = false;
                    app.reset_input();
                    dirty = true;
                }
                Outcome::Redraw => dirty = true,
                _ => {}
            }
            app.set_vim(view.vim());
            continue;
        }
        match app.event(event, area, aspect)? {
            Outcome::Wait => {}
            Outcome::Config => {
                if let Some((settings, scope, palette)) = &configuration {
                    config_view.get_or_insert_with(|| {
                        ConfigView::new(settings.clone(), scope.clone(), vim, *palette)
                    });
                    config_open = true;
                    app.reset_input();
                    dirty = true;
                }
            }
            Outcome::Redraw => dirty = true,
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
