use std::{
    io,
    time::{Duration, Instant},
};

use crossterm::event::{Event, KeyCode, KeyEventKind};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};

use crate::{
    api::{DirectoryPage, DirectoryRequest, Error as ApiError},
    appearance::Appearance,
    config::{Config, Scope},
    palette::TerminalPalette,
    snapshot::{ByteAttribution, EntryId, IndexedAge, Snapshot, SnapshotTimes},
    tui::{
        FrameError, FrameSource, MapApp, Options, Outcome, config::ConfigView,
        terminal_metrics as metrics,
    },
};

use super::{MapInput, cell_aspect, with_terminal_appearance};

const FRAME_INTERVAL: Duration = Duration::from_millis(50);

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
    mut options: Options,
    config: Config,
    scope: Scope,
    mut palette: TerminalPalette,
    automatic: bool,
    mut fetch: impl FnMut(&DirectoryRequest) -> Result<DirectoryPage, ApiError>,
) -> Result<(), FrameError> {
    options.resolve_for_terminal();
    super::sync_options_theme(&mut options, palette);
    with_terminal_appearance(
        "the indexed disk map",
        "map",
        options.mouse,
        automatic,
        |terminal, _session| {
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
                    let mut page_options = options;
                    super::sync_options_theme(&mut page_options, palette);
                    let mut app = MapApp::new(
                        &snapshot,
                        page_options,
                        super::TerminalMapSource::new(palette),
                    );
                    app.set_vim(vim);
                    app.set_config_available(true);
                    app.mark_indexed_page();
                    let movement = paged_loop(
                        terminal,
                        &mut input,
                        app,
                        Some((config.clone(), scope.clone(), palette)),
                        vim,
                        Some(edges),
                        &mut palette,
                    )?;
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

fn paged_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    reader: &mut MapInput,
    mut app: MapApp<'_, impl FrameSource>,
    mut configuration: Option<(Config, Scope, TerminalPalette)>,
    vim: bool,
    edges: Option<PageEdges>,
    palette: &mut TerminalPalette,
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
        let now = Instant::now();
        let pane = if config_open { "config" } else { "map" };
        if dirty && now >= next_draw {
            metrics::render(pane, || {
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
            palette.theme = theme;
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
        let kind = metrics::event_kind(&event);
        if let Event::Resize(width, height) = event {
            area = Rect::new(0, 0, width, height);
            aspect = cell_aspect(width, height);
        }
        if let Some(view) = config_view.as_mut().filter(|_| config_open) {
            match metrics::input(pane, kind, || view.event(event)) {
                Outcome::Quit => {
                    config_open = false;
                    app.reset_input();
                    metrics::enter("map");
                    metrics::invalidate(&mut dirty, "map");
                }
                Outcome::Redraw => metrics::invalidate(&mut dirty, pane),
                _ => {}
            }
            app.set_vim(view.vim());
            requested |= dirty;
            continue;
        }
        if let Some(edges) = edges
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
        match metrics::input(pane, kind, || app.event(event, area, aspect))? {
            Outcome::Wait => {}
            Outcome::Config => {
                if let Some((settings, scope, palette)) = &configuration {
                    config_view.get_or_insert_with(|| {
                        ConfigView::new(settings.clone(), scope.clone(), vim, *palette)
                    });
                    config_open = true;
                    app.reset_input();
                    metrics::enter("config");
                    metrics::invalidate(&mut dirty, "config");
                }
            }
            Outcome::Redraw => metrics::invalidate(&mut dirty, pane),
            Outcome::Quit => return Ok(MapExit::Quit),
            _ => {}
        }
        if let Some(edges) = edges
            && app.state.root() != edges.root
        {
            return Ok(MapExit::Directory(app.state.root()));
        }
        requested |= dirty;
    }
}
