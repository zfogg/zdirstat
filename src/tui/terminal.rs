use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::io::Write;

#[cfg(unix)]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
};
use crossterm::{
    cursor::{Hide, Show},
    event::{DisableMouseCapture, EnableMouseCapture},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};
use termina::Event;

#[cfg(windows)]
use termina::Terminal as _;

use super::{FrameError, FrameSource, MapApp, Options, Outcome, TerminalMapSource};
use crate::{appearance::Appearance, snapshot::Snapshot};

#[cfg(unix)]
use {
    super::terminal_input,
    crate::appearance::{QueryCache, known_osc_terminal},
};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// Open an interactive terminal with the production map renderer and terminal appearance.
pub fn run_map(
    snapshot: &Snapshot,
    options: Options,
    appearance: Appearance,
) -> Result<(), FrameError> {
    // On Windows the native console event reader starts after the bounded
    // query returns. Keep its result for the session without a second reader.
    #[cfg(windows)]
    let appearance = Appearance {
        theme: Some(appearance.resolve_cli()),
        ..appearance
    };
    let palette = appearance.palette(&io::stdout());
    run_with_input(
        snapshot,
        options,
        TerminalMapSource::new(palette),
        appearance.eligible(),
    )
}

/// Open an interactive terminal with a caller-supplied renderer and fixed appearance.
pub fn run(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
) -> Result<(), FrameError> {
    run_with_input(snapshot, options, renderer, false)
}

fn run_with_input(
    snapshot: &Snapshot,
    options: Options,
    renderer: impl FrameSource,
    automatic: bool,
) -> Result<(), FrameError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("the disk map requires an interactive terminal").into());
    }
    let mut input = Inputs::new(automatic)?;
    let mut session = Session::default();
    session.enter(options.mouse, input.reports_focus())?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = event_loop(
        &mut terminal,
        &mut input,
        MapApp::new(snapshot, options, renderer),
    );
    // Give an outstanding reply its original bounded window while raw input is
    // still owned here. There is never a reader or timer left running on exit.
    let drained = input.finish();
    let restored = session.restore();
    result
        .and(drained.map_err(Into::into))
        .and(restored.map_err(Into::into))
}

struct Inputs {
    #[cfg(unix)]
    reader: terminal_input::Reader,
    #[cfg(unix)]
    cache: Option<QueryCache>,
    #[cfg(windows)]
    reader: termina::EventReader,
    // The platform handle owns the original console modes and restores them on drop.
    #[cfg(windows)]
    _console: termina::PlatformTerminal,
}

impl Inputs {
    fn new(_automatic: bool) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                reader: terminal_input::Reader::new()?,
                cache: _automatic.then(|| QueryCache::new(known_osc_terminal())),
            })
        }
        #[cfg(windows)]
        {
            // Use native console records for mouse and resize input.
            let mut console =
                termina::PlatformTerminal::with_mode(termina::windows::InputReaderMode::Legacy)?;
            console.enter_raw_mode()?;
            Ok(Self {
                reader: console.event_reader(),
                _console: console,
            })
        }
    }

    fn reports_focus(&self) -> bool {
        #[cfg(unix)]
        {
            self.cache.is_some()
        }
        #[cfg(windows)]
        {
            false
        }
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

    fn read(
        &mut self,
        draw_at: Option<Instant>,
        _app: &mut MapApp<'_, impl FrameSource>,
    ) -> io::Result<(Option<Event>, bool)> {
        #[cfg(unix)]
        {
            if let Some(cache) = &mut self.cache {
                cache.expire(Instant::now());
            }
            let pending = self.cache.as_ref().and_then(QueryCache::pending);
            let deadline = [draw_at, pending].into_iter().flatten().min();
            match self.reader.read(deadline)? {
                Some(terminal_input::Input::User(event)) => Ok((Some(event), false)),
                Some(terminal_input::Input::Background(color)) => {
                    let theme = self
                        .cache
                        .as_mut()
                        .and_then(|cache| cache.reply(Instant::now(), &color));
                    if let Some(theme) = theme {
                        _app.set_theme(theme);
                    }
                    Ok((None, theme.is_some()))
                }
                None => Ok((None, false)),
            }
        }
        #[cfg(windows)]
        {
            let timeout = draw_at.map(|when| when.saturating_duration_since(Instant::now()));
            if self.reader.poll(timeout, |_| true)? {
                return Ok((Some(self.reader.read(|_| true)?), false));
            }
            Ok((None, false))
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
    input: &mut Inputs,
    mut app: MapApp<'_, impl FrameSource>,
) -> Result<(), FrameError> {
    let size = terminal.size()?;
    let mut area = Rect::new(0, 0, size.width, size.height);
    let mut aspect = cell_aspect(area.width, area.height);
    let mut dirty = true;
    let mut requested = true;
    let mut next_draw = Instant::now();
    loop {
        let now = Instant::now();
        if dirty && now >= next_draw {
            terminal.try_draw(|frame| {
                let current = frame.area();
                if current != area {
                    area = current;
                    aspect = cell_aspect(area.width, area.height);
                }
                app.draw(frame, aspect).map_err(io::Error::other)
            })?;
            dirty = false;
            next_draw = now + FRAME_INTERVAL;
            if std::mem::take(&mut requested) {
                input.request()?;
            }
        }
        let (event, theme_changed) = input.read(dirty.then_some(next_draw), &mut app)?;
        dirty |= theme_changed;
        let Some(event) = event else { continue };
        if let Event::WindowResized(size) = event {
            let (width, height) = (size.cols, size.rows);
            area = Rect::new(0, 0, width, height);
            aspect = cell_aspect(width, height);
        }
        if event == Event::FocusIn {
            input.request()?;
        }
        match app.event(event, area, aspect)? {
            Outcome::Wait => {}
            Outcome::Redraw => {
                dirty = true;
                requested = true;
            }
            Outcome::Quit => return Ok(()),
        }
    }
}

fn cell_aspect(columns: u16, rows: u16) -> f64 {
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
    screen: bool,
    mouse: bool,
    #[cfg(unix)]
    paste: bool,
    #[cfg(unix)]
    focus: bool,
}

impl Session {
    fn enter(&mut self, mouse: bool, _report_focus: bool) -> io::Result<()> {
        #[cfg(unix)]
        {
            terminal::enable_raw_mode()?;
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
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
