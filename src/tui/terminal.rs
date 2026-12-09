use std::{
    collections::HashMap,
    io::{self, IsTerminal},
    num::NonZeroU16,
    path::PathBuf,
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
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect, widgets::Paragraph};

use super::{
    FrameError, FrameSource, MapApp, MapState, Options, Outcome, TerminalMapSource,
    config::ConfigView,
    input::{Action, Context, Input},
    live::{LiveFeed, LiveView},
    search::SearchPane,
};
use crate::{
    api::Client,
    config::{Config, Scope},
    palette::TerminalPalette,
    query::{self, Query, View},
    snapshot::Snapshot,
};

const DEFAULT_FPS: NonZeroU16 = NonZeroU16::new(60).unwrap();
const BACKGROUND_POLL: Duration = Duration::from_millis(16);

#[derive(Default)]
struct Workspace {
    client: Option<Client>,
    feed: Option<LiveFeed>,
    search: Option<SearchPane>,
    search_open: bool,
    starts_in_search: bool,
    maps: HashMap<PathBuf, (MapState, Arc<Snapshot>)>,
}

pub(super) fn run_query(
    search: SearchPane,
    client: Option<Client>,
    options: Options,
    palette: TerminalPalette,
    vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    with_terminal("indexed search", options.mouse, |terminal| {
        let workspace = Workspace {
            client,
            search: Some(search),
            search_open: true,
            starts_in_search: true,
            ..Workspace::default()
        };
        event_loop(
            terminal,
            None,
            options,
            None,
            Some((workspace, TerminalMapSource::new(palette), palette)),
            vim,
            fps,
        )
    })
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
    with_terminal("the disk map", options.mouse, |terminal| {
        let mut app = MapApp::new(snapshot, options, renderer);
        app.set_vim(vim);
        event_loop(terminal, Some(app), options, None, None, vim, DEFAULT_FPS)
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
    let vim = config.open(scope.clone())?.vim_bindings()?;
    with_terminal("the disk map", options.mouse, |terminal| {
        let mut app = MapApp::new(snapshot, options, renderer);
        app.set_vim(vim);
        app.set_config_available(true);
        event_loop(
            terminal,
            Some(app),
            options,
            Some((config, scope, palette)),
            None,
            vim,
            fps,
        )
    })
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
    let vim = config.open(scope.clone())?.vim_bindings()?;
    let name = format!(
        "indexed view at {} (start the installed zdirstat daemon or zdirstat server)",
        client.endpoint()
    );
    with_terminal(&name, options.mouse, |terminal| {
        let feed = LiveFeed::start(client.clone(), root, canonical, frame_interval(fps))?;
        let workspace = Workspace {
            client: Some(client),
            feed: Some(feed),
            ..Workspace::default()
        };
        event_loop(
            terminal,
            None,
            options,
            Some((config, scope, palette)),
            Some((workspace, renderer, palette)),
            vim,
            fps,
        )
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

fn event_loop<R: FrameSource>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut app: Option<MapApp<'_, R>>,
    options: Options,
    configuration: Option<(Config, Scope, TerminalPalette)>,
    workspace: Option<(Workspace, R, TerminalPalette)>,
    mut vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    let interval = frame_interval(fps);
    let (mut workspace, mut live_renderer, palette) = match workspace {
        Some((workspace, renderer, palette)) => (Some(workspace), Some(renderer), Some(palette)),
        None => (None, None, None),
    };
    let mut live_state = LiveView::default();
    let mut waiting_input = Input::new(vim);
    waiting_input.set_config_available(configuration.is_some());
    let size = terminal.size()?;
    let mut area = Rect::new(0, 0, size.width, size.height);
    let mut aspect = cell_aspect(area.width, area.height);
    let mut dirty = true;
    let mut next_draw = Instant::now();
    let mut config_view = None::<ConfigView>;
    let mut config_open = false;
    loop {
        if let Some(feed) = workspace
            .as_mut()
            .and_then(|workspace| workspace.feed.as_mut())
            && feed.view.has_changed().map_err(io::Error::other)?
        {
            live_state = feed.view.borrow_and_update().clone();
            dirty = true;
        }
        if let Some(workspace) = &mut workspace
            && let Some(search) = &mut workspace.search
        {
            dirty |= search.poll()?;
            if workspace.search_open
                && !config_open
                && let Some((root, _, selected, snapshot)) = search.take_jump()
            {
                let snapshot = Arc::new(snapshot);
                let same_root = app
                    .as_ref()
                    .is_some_and(|map| map.snapshot.root().path == root);
                if !same_root && let Some(client) = &workspace.client {
                    workspace.feed = Some(LiveFeed::start(
                        client.clone(),
                        root.clone(),
                        root.clone(),
                        interval,
                    )?);
                    live_state = LiveView {
                        snapshot: Some(snapshot.clone()),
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
                    } else if let Some((previous_root, state, previous_snapshot)) =
                        map.switch_root(target, workspace.maps.remove(&root))
                    {
                        workspace
                            .maps
                            .insert(previous_root, (state, previous_snapshot));
                    }
                } else if let Some(renderer) = live_renderer.take() {
                    let mut map = MapApp::shared(target, options, renderer);
                    map.input
                        .set_workspace_available(true, workspace.client.is_some());
                    map.set_vim(vim);
                    map.set_config_available(configuration.is_some());
                    app = Some(map);
                }
                if let Some(map) = &mut app {
                    map.jump(selected);
                }
                workspace.search_open = false;
                dirty = true;
            }
        }
        let endpoint = workspace
            .as_ref()
            .and_then(|workspace| workspace.feed.as_ref())
            .map(|feed| feed.endpoint.clone());
        let now = Instant::now();
        if dirty && now >= next_draw {
            if let Some(snapshot) = live_state.snapshot.clone() {
                if let Some(app) = &mut app {
                    app.replace_snapshot(snapshot);
                } else if let Some(renderer) = live_renderer.take() {
                    let mut map = MapApp::shared(snapshot, options, renderer);
                    map.set_vim(vim);
                    map.set_config_available(configuration.is_some());
                    map.input.set_workspace_available(true, true);
                    app = Some(map);
                }
            }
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
                    let body = if endpoint.is_some() { live_layout(area) } else { area };
                    if endpoint.is_some() {
                    let status = crate::map::escape_label(
                        std::ffi::OsStr::new(&live_state.status()), options.glyphs,
                    );
                    frame.render_widget(Paragraph::new(status), Rect::new(area.x, area.y, area.width, area.height.min(1)));
                    }
                    if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.search_open) {
                        if let (Some(search), Some(palette)) = (&mut workspace.search, palette) {
                            search.draw(frame, body, palette, options.glyphs);
                        }
                        Ok(())
                    } else if let Some(app) = &mut app {
                        app.draw_in(frame, body, aspect).map_err(io::Error::other)
                    } else if let Some(endpoint) = &endpoint {
                        let hint = format!("{endpoint}\nStart the installed zdirstat daemon or run zdirstat server.\nq / Esc Close");
                        frame.render_widget(Paragraph::new(hint).wrap(ratatui::widgets::Wrap { trim: true }), body);
                        Ok(())
                    } else {
                        Ok(())
                    }
                }
            })?;
            dirty = false;
            next_draw = now + interval;
        }
        let delay = dirty.then(|| next_draw.saturating_duration_since(Instant::now()));
        let delay = if endpoint.is_some()
            || workspace
                .as_ref()
                .is_some_and(|workspace| workspace.search_open)
        {
            Some(delay.map_or(BACKGROUND_POLL, |delay| delay.min(BACKGROUND_POLL)))
        } else {
            delay
        };
        if let Some(delay) = delay {
            if !event::poll(delay)? {
                continue;
            }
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
                    if let Some(app) = &mut app {
                        app.reset_input();
                    }
                    dirty = true;
                }
                Outcome::Redraw => dirty = true,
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
        if let Some(workspace) = workspace.as_mut().filter(|workspace| workspace.search_open) {
            if let Some(search) = &mut workspace.search
                && search.event(&event) == Outcome::Quit
            {
                if let Some(app) = &mut app {
                    workspace.search_open = false;
                    search.reset_input();
                    app.reset_input();
                } else {
                    return Ok(());
                }
            }
            dirty = true;
            continue;
        }
        let outcome = if let Some(app) = &mut app {
            app.event(
                event,
                if endpoint.is_some() {
                    live_layout(area)
                } else {
                    area
                },
                aspect,
            )?
        } else if let Event::Key(key) = event {
            match waiting_input.resolve(key, Context::Map) {
                Some(Action::Quit | Action::Escape) => Outcome::Quit,
                Some(Action::Config) => Outcome::Config,
                _ => Outcome::Wait,
            }
        } else {
            Outcome::Redraw
        };
        match outcome {
            Outcome::Wait => {}
            Outcome::Config => {
                if let Some((settings, scope, palette)) = &configuration {
                    config_view.get_or_insert_with(|| {
                        ConfigView::new(settings.clone(), scope.clone(), vim, *palette)
                    });
                    config_open = true;
                    if let Some(app) = &mut app {
                        app.reset_input();
                    }
                    dirty = true;
                }
            }
            Outcome::Redraw => dirty = true,
            Outcome::Search | Outcome::Quit
                if workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.starts_in_search)
                    || outcome == Outcome::Search =>
            {
                if let Some(workspace) = &mut workspace {
                    if workspace.search.is_none()
                        && let (Some(client), Some(map)) = (&workspace.client, &app)
                    {
                        let query = Query {
                            view: View::Search,
                            text: Default::default(),
                            scope: Some(map.snapshot.root().path.clone()),
                            metric: map.options.metric,
                            filters: Default::default(),
                        };
                        workspace.search = Some(SearchPane::open(
                            Box::new(query::Managed::new(client.clone())?),
                            query,
                            String::new(),
                            50,
                            vim,
                            true,
                        )?);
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
    }
}

fn live_layout(area: Rect) -> Rect {
    let status = area.height.min(1);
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
