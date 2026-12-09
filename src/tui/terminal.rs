use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

#[cfg(unix)]
use super::terminal_input;
#[cfg(unix)]
use crate::appearance::{QueryCache, known_osc_terminal};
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
#[cfg(unix)]
use std::io::Write;

use super::{
    FrameError, FrameSource, MapApp, Options, Outcome, TerminalMapSource, config::ConfigView,
};
use crate::{
    appearance::Appearance,
    config::{Config, Scope},
    palette::{TerminalPalette, Theme},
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
    run_app(snapshot, options, renderer, vim, None, false)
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
    let vim = config.open(scope.clone())?.vim_bindings()?;
    run_app(
        snapshot,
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
    snapshot: &Snapshot,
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
        snapshot,
        options,
        TerminalMapSource::new(palette),
        vim,
        Some((config, scope, palette)),
        appearance.eligible(),
    )
}

fn run_app(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    vim: bool,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    automatic: bool,
) -> Result<(), FrameError> {
    with_session("the disk map", options.mouse, automatic, |terminal| {
        let mut input = MapInput::new(automatic)?;
        let mut app = MapApp::new(snapshot, options, renderer);
        app.set_vim(vim);
        app.set_config_available(configuration.is_some());
        let result = event_loop(terminal, &mut input, app, configuration, vim);
        result.and(input.finish().map_err(Into::into))
    })
}

pub(super) fn with_terminal(
    view: &str,
    mouse: bool,
    run: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), FrameError>,
) -> Result<(), FrameError> {
    with_session(view, mouse, false, run)
}

fn with_session(
    view: &str,
    mouse: bool,
    report_focus: bool,
    run: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), FrameError>,
) -> Result<(), FrameError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(format!("{view} requires an interactive terminal")).into());
    }
    let mut session = Session::default();
    session.enter(mouse, report_focus)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = run(&mut terminal);
    let restored = session.restore();
    result.and(restored.map_err(Into::into))
}

/// The map and its Config route share this one reader for the full session.
struct MapInput {
    #[cfg(unix)]
    reader: terminal_input::Reader,
    #[cfg(unix)]
    cache: Option<QueryCache>,
}

impl MapInput {
    fn new(_automatic: bool) -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            reader: terminal_input::Reader::new()?,
            #[cfg(unix)]
            cache: _automatic.then(|| QueryCache::new(known_osc_terminal())),
        })
    }

    fn request(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(cache) = &mut self.cache {
            let now = Instant::now();
            cache.expire(now);
            if cache.due(now) {
                let mut stdout = io::stdout().lock();
                stdout.write_all(b"\x1b]11;?\x07")?;
                stdout.flush()?;
                cache.started(Instant::now());
            }
        }
        Ok(())
    }

    fn read(&mut self, draw_at: Option<Instant>) -> io::Result<(Option<Event>, Option<Theme>)> {
        #[cfg(unix)]
        {
            if let Some(cache) = &mut self.cache {
                cache.expire(Instant::now());
            }
            let pending = self.cache.as_ref().and_then(QueryCache::pending);
            let deadline = [draw_at, pending].into_iter().flatten().min();
            match self.reader.read(deadline)? {
                Some(terminal_input::Input::User(event)) => {
                    Ok((terminal_input::map_event(event), None))
                }
                Some(terminal_input::Input::Background(color)) => {
                    let theme = self
                        .cache
                        .as_mut()
                        .and_then(|cache| cache.reply(Instant::now(), &color));
                    Ok((None, theme))
                }
                None => Ok((None, None)),
            }
        }
        #[cfg(windows)]
        {
            use crossterm::event;
            if let Some(deadline) = draw_at
                && !event::poll(deadline.saturating_duration_since(Instant::now()))?
            {
                return Ok((None, None));
            }
            Ok((Some(event::read()?), None))
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(deadline) = self.cache.as_ref().and_then(QueryCache::pending) {
            while Instant::now() < deadline {
                if matches!(
                    self.reader.read(Some(deadline))?,
                    Some(terminal_input::Input::Background(_)) | None
                ) {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    input: &mut MapInput,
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
            if std::mem::take(&mut requested) {
                input.request()?;
            }
        }
        let (event, theme) = input.read(dirty.then_some(next_draw))?;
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
            input.request()?;
        }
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
            requested |= dirty;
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
    raw: bool,
    screen: bool,
    mouse: bool,
    #[cfg(unix)]
    paste: bool,
    #[cfg(unix)]
    focus: bool,
}

impl Session {
    fn enter(&mut self, mouse: bool, _report_focus: bool) -> io::Result<()> {
        terminal::enable_raw_mode()?;
        self.raw = true;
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
