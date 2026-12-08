use std::{
    collections::HashMap,
    ffi::OsStr,
    time::{SystemTime, UNIX_EPOCH},
};

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};

use super::{FrameError, FrameRequest, FrameSource, Glyphs, MapFrame, Options, Theme};
use crate::{
    map::{CellRect, StyleRole, TerminalFrame, Tile, TileId},
    snapshot::{ByteMetric, Bytes, Coverage, Entry, EntryId, EntryKind, Snapshot},
    tui::{MapState, VisibleTiles},
};

const HELP: &[&[(&str, &str)]] = &[
    &[("Arrows", "Select visible tile")],
    &[("+ / -", "Zoom around selection")],
    &[("Shift+Arrows", "Pan")],
    &[("Enter", "Open or inspect selection")],
    &[("Backspace", "Parent / close list")],
    &[("Tab", "List entries"), ("D", "Details")],
    &[("Mouse", "Click, wheel zoom, drag")],
    &[("? / Esc", "Close help"), ("Q", "Quit")],
];

pub struct MapApp<'a, R> {
    pub(super) snapshot: &'a Snapshot,
    pub(super) state: MapState,
    pub(super) options: Options,
    renderer: R,
    children: HashMap<EntryId, Vec<EntryId>>,
    cached: Option<(FrameRequest, MapFrame, VisibleTiles)>,
    groups: HashMap<TileId, Tile>,
    pub(super) painted: Painted,
    pub(super) list: Option<EntryList>,
    pub(super) overlay: Option<Overlay>,
    pub(super) drag: Option<super::input::Drag>,
}

#[derive(Default)]
pub(super) struct Painted {
    pub area: Option<Rect>,
    pub root: Option<EntryId>,
    pub pane: Rect,
    pub cells: Option<TerminalFrame>,
    pub groups: HashMap<TileId, Tile>,
    pub open: Option<(Rect, TileId)>,
    pub ancestors: Vec<(Rect, EntryId)>,
    pub rows: Vec<(Rect, EntryId)>,
}

pub(super) struct EntryList {
    pub title: &'static str,
    pub entries: Vec<EntryId>,
    pub focus: usize,
}

pub(super) enum Overlay {
    Help,
    Details { scroll: u16 },
}

impl<'a, R: FrameSource> MapApp<'a, R> {
    pub fn new(snapshot: &'a Snapshot, options: Options, renderer: R) -> Self {
        let mut children = HashMap::<EntryId, Vec<EntryId>>::new();
        for entry in snapshot.entries() {
            if let Some(parent) = entry.parent {
                children.entry(parent).or_default().push(entry.id);
            }
        }
        for entries in children.values_mut() {
            entries.sort_by(|a, b| {
                snapshot
                    .entry(*a)
                    .unwrap()
                    .path
                    .cmp(&snapshot.entry(*b).unwrap().path)
            });
        }
        Self {
            snapshot,
            state: MapState::new(snapshot),
            options,
            renderer,
            children,
            cached: None,
            groups: HashMap::new(),
            painted: Painted::default(),
            list: None,
            overlay: None,
            drag: None,
        }
    }

    pub fn state(&self) -> &MapState {
        &self.state
    }

    pub(super) fn show_entries(&mut self) {
        let entries = self
            .children
            .get(&self.state.root())
            .cloned()
            .unwrap_or_default();
        let focus = entries
            .iter()
            .position(|id| Some(TileId::Entry(*id)) == self.state.selection())
            .unwrap_or(0);
        self.list = Some(EntryList {
            title: "Entries",
            entries,
            focus,
        });
        self.invalidate_pointer_targets();
    }

    pub(super) fn group_members(&self, id: TileId) -> Option<Vec<EntryId>> {
        self.groups.get(&id).map(|group| group.members.clone())
    }

    pub(super) fn select(&mut self, id: TileId) {
        self.state.select(id);
        self.remember_group();
    }

    fn remember_group(&mut self) {
        if let Some(id @ TileId::Group(_)) = self.state.selection()
            && let Some(group) = self
                .cached
                .as_ref()
                .and_then(|(_, frame, _)| frame.layout.tiles.iter().find(|tile| tile.id == id))
        {
            self.groups.insert(id, group.clone());
        }
    }

    pub(super) fn pick(&mut self, id: TileId) {
        self.state.select(id);
        if let Some(group) = self.painted.groups.get(&id) {
            self.groups.insert(id, group.clone());
        }
    }

    pub(super) fn map(
        &mut self,
        area: Rect,
        aspect: f64,
    ) -> Result<Option<&VisibleTiles>, FrameError> {
        let pane = Regions::new(area).map;
        if pane.is_empty() {
            return Ok(None);
        }
        let request = FrameRequest {
            root: self.state.root(),
            metric: self.options.metric,
            pane: cell_rect(pane),
            cell_aspect: aspect,
            viewport: self.state.viewport(),
            glyphs: self.options.glyphs,
        };
        if self
            .cached
            .as_ref()
            .is_none_or(|(previous, _, _)| *previous != request)
        {
            let frame = self.renderer.frame(self.snapshot, request)?;
            let visible = VisibleTiles::new(&frame.cells, request.pane);
            self.cached = Some((request, frame, visible));
            self.remember_group();
        }
        Ok(self.cached.as_ref().map(|(_, _, visible)| visible))
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, cell_aspect: f64) -> Result<(), FrameError> {
        let area = frame.area();
        if self.painted.area != Some(area) {
            self.invalidate_pointer_targets();
        }
        let regions = Regions::new(area);
        let mut painted = Painted {
            area: Some(area),
            root: Some(self.state.root()),
            pane: regions.map,
            ..Painted::default()
        };
        let mut colors = Colors::new(self.options.theme);
        colors.base = self.style(StyleRole::Canvas, colors.base);
        colors.panel = self.style(StyleRole::Panel, colors.panel);
        colors.focus = self
            .style(StyleRole::Focus, colors.focus)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        let buf = frame.buffer_mut();
        buf.set_style(area, colors.base);
        if area.is_empty() {
            self.painted = painted;
            return Ok(());
        }
        if self.list.is_none() && self.overlay.is_none() {
            self.map(area, cell_aspect)?;
        }
        let (path, info) = self.details();
        let root = self.snapshot.root();
        let root_path = self.label(root.path.as_os_str());
        if area.height == 1 {
            let (root_area, active_area) = if area.width >= 12 && root_path != path {
                let half = area.width / 2;
                (
                    Rect::new(area.x, area.y, half, 1),
                    Rect::new(area.x + half, area.y, area.width - half, 1),
                )
            } else {
                (Rect::default(), area)
            };
            path_header(buf, root_area, "", &root_path, colors.base);
            path_header(buf, active_area, "> ", &path, colors.focus);
            self.painted = painted;
            return Ok(());
        }
        path_header(buf, row(area, 0), "Root ", &root_path, colors.base);
        path_header(buf, row(area, 1), "> ", &path, colors.focus);
        if area.height >= 4 {
            self.draw_breadcrumbs(buf, row(area, 2), colors, &mut painted);
        }
        if area.height >= 5 {
            let metric = self
                .cached
                .as_ref()
                .filter(|(request, _, _)| request.root == self.state.root())
                .map_or(self.options.metric, |(_, frame, _)| frame.layout.metric);
            let fallback = metric != self.options.metric;
            let current = self.snapshot.entry(self.state.root()).unwrap();
            let coverage = coverage(current.coverage);
            let status = if area.width < 60 {
                let caption = match (metric, fallback) {
                    (ByteMetric::Allocated, _) => "Alloc",
                    (ByteMetric::Apparent, false) => "App",
                    (ByteMetric::Apparent, true) => "App (fallback)",
                };
                let scan_time = epoch_seconds(self.snapshot.times().finished_at);
                format!("Dir {coverage} | {caption} | Scan {scan_time}")
            } else {
                let switched = if fallback { " (fallback)" } else { "" };
                format!(
                    "Dir {coverage} | {}{switched} | Scan {} | {} scan issue(s)",
                    metric_name(metric),
                    time(Some(self.snapshot.times().finished_at)),
                    self.snapshot.issues().len()
                )
            };
            text(buf, row(area, 3), status, colors.base);
        }
        if area.height > 2 {
            let footer = if area.width >= 76 {
                "Arrows Select | +/- Zoom | Shift+Arrows Pan | Enter Open | Backspace Up | ?"
            } else if area.width >= 36 {
                "Arrows +/- Shift | Enter Back | ?"
            } else {
                "? Help | Q Quit"
            };
            text(buf, row(area, area.height - 1), footer, colors.base);
        }
        if let Some(overlay) = &self.overlay {
            match overlay {
                Overlay::Help => {
                    painted.ancestors.clear();
                    self.shortcut_help(colors.panel).render(regions.body, buf);
                }
                Overlay::Details { scroll } => {
                    let current = self.snapshot.entry(self.state.root()).unwrap();
                    let mut details = info;
                    if Line::from(path.as_str()).width() + 2 > usize::from(area.width) {
                        details.push(path);
                    }
                    details.push(format!("Directory coverage {}", coverage(current.coverage)));
                    details.push(format!(
                        "Snapshot {}",
                        time(Some(self.snapshot.times().finished_at))
                    ));
                    details.push(format!("Scan-wide issues {}", self.snapshot.issues().len()));
                    Paragraph::new(details.join("\n"))
                        .style(colors.panel)
                        .wrap(Wrap { trim: false })
                        .scroll((*scroll, 0))
                        .render(regions.body, buf)
                }
            }
        } else if let Some(list) = &self.list {
            draw_list(
                buf,
                regions.body,
                list,
                self.snapshot,
                |entry| self.entry_name(entry),
                colors,
                &mut painted,
            );
        } else {
            self.draw_map(buf, &regions, colors, &mut painted);
            if !regions.details.is_empty() {
                buf.set_style(regions.details, colors.panel);
                let open = self.state.selection().filter(|id| self.can_open(*id));
                let (details, height) = if let Some(id) = open {
                    let button = row(regions.details, 0);
                    text(buf, button, "[ Open ]", colors.focus);
                    painted.open =
                        Some((Rect::new(button.x, button.y, button.width.min(8), 1), id));
                    (row(regions.details, 1), regions.details.height - 1)
                } else {
                    (regions.details, regions.details.height)
                };
                let body = Rect::new(details.x, details.y, details.width, height);
                Paragraph::new(info.join("\n"))
                    .style(colors.panel)
                    .render(body, buf);
            }
        }
        self.painted = painted;
        Ok(())
    }

    fn draw_breadcrumbs(
        &self,
        buf: &mut Buffer,
        area: Rect,
        colors: Colors,
        painted: &mut Painted,
    ) {
        let current = self.snapshot.entry(self.state.root()).unwrap();
        let mut trail = vec![current];
        while let Some(entry) = trail
            .last()
            .and_then(|entry| entry.parent)
            .and_then(|id| self.snapshot.entry(id))
        {
            trail.push(entry);
        }
        let mut x = area.x;
        let limit = (usize::from(area.width) / 4).max(1);
        let count = trail.len().min(limit);
        // In a deep path keep the scan root and the closest ancestors clickable.
        for entry in trail
            .iter()
            .rev()
            .take(1)
            .chain(trail[..count.saturating_sub(1)].iter().rev())
        {
            let name = self.entry_name(entry);
            let width =
                ((Line::from(name.as_str()).width() + 3) as u16).min(area.width / count as u16);
            let rect = Rect::new(x, area.y, width, 1);
            text(buf, rect, format!(" {name} "), colors.panel);
            if entry.id != current.id {
                painted.ancestors.push((rect, entry.id));
            }
            x += width;
        }
    }

    fn draw_map(&self, buf: &mut Buffer, regions: &Regions, colors: Colors, painted: &mut Painted) {
        if regions.map.is_empty() {
            return;
        }
        let Some((_, map, visible)) = &self.cached else {
            return;
        };
        let styles: HashMap<_, _> = map
            .layout
            .tiles
            .iter()
            .map(|tile| {
                let style = if self.state.selection() == Some(tile.id) {
                    self.style(StyleRole::Selection, colors.focus)
                        .add_modifier(Modifier::REVERSED)
                } else {
                    self.style(tile.style, colors.tile(tile.style))
                };
                (tile.id, style)
            })
            .collect();
        for cell in map.cells.tiles() {
            if let Some(style) = styles.get(&cell.id) {
                buf.set_style(rect(cell.rect).intersection(regions.map), *style);
            }
        }
        let marker = self.state.selection().and_then(|id| visible.first_cell(id));
        for (y, row) in (regions.map.top()..regions.map.bottom()).zip(&map.symbols) {
            for (x, symbol) in (regions.map.left()..regions.map.right()).zip(row) {
                if marker == Some((x, y)) {
                    buf[(x, y)].set_symbol(">");
                } else if !symbol.is_empty() {
                    buf[(x, y)].set_symbol(symbol);
                }
            }
        }
        if map.cells.tiles().is_empty() {
            let root = self.snapshot.entry(self.state.root()).unwrap();
            let message =
                if !self.children.contains_key(&root.id) && root.coverage == Coverage::Complete {
                    "Empty directory"
                } else {
                    "No measurable tiles. Tab lists entries."
                };
            text(buf, row(regions.map, 0), message, colors.base);
        }
        if let Some(legend) = regions.legend {
            text(buf, legend, map.age_legend.clone(), colors.base);
        }
        painted.cells = Some(map.cells.clone());
        painted.groups = map
            .layout
            .tiles
            .iter()
            .filter(|tile| matches!(tile.id, TileId::Group(_)) && visible.rect(tile.id).is_some())
            .map(|tile| (tile.id, tile.clone()))
            .collect();
    }

    pub(super) fn can_open(&self, id: TileId) -> bool {
        match id {
            TileId::Entry(id) => self
                .snapshot
                .entry(id)
                .is_some_and(|e| e.kind == EntryKind::Directory),
            TileId::Group(_) => self.groups.contains_key(&id),
        }
    }

    fn style(&self, role: StyleRole, fallback: Style) -> Style {
        if self.options.theme == Theme::Monochrome {
            fallback
        } else {
            self.renderer.style(role).unwrap_or(fallback)
        }
    }

    fn shortcut_help(&self, panel: Style) -> Paragraph<'static> {
        let accent = match self.options.theme {
            Theme::Dark => Color::Rgb(89, 242, 223),
            Theme::Light => Color::Rgb(0, 105, 93),
            Theme::Monochrome => Color::Reset,
        };
        let accent = self.style(StyleRole::Focus, Style::new().fg(accent)).fg;
        let key_style = Style {
            fg: accent,
            ..Style::new().add_modifier(Modifier::BOLD)
        };
        let lines: Vec<_> = HELP
            .iter()
            .map(|row| {
                let mut spans = Vec::new();
                for &(keys, description) in *row {
                    if !spans.is_empty() {
                        spans.push(Span::raw("    "));
                    }
                    spans.extend([
                        Span::styled(keys, key_style),
                        Span::raw("  "),
                        Span::raw(description),
                    ]);
                }
                Line::from(spans)
            })
            .collect();
        Paragraph::new(lines)
            .style(panel)
            .wrap(Wrap { trim: false })
    }

    fn label(&self, name: &OsStr) -> String {
        let glyphs = self.options.glyphs;
        self.renderer
            .escape_label(name, glyphs)
            .unwrap_or_else(|| safe(name, glyphs))
    }

    fn entry_name(&self, entry: &Entry) -> String {
        self.label(entry.path.file_name().unwrap_or(entry.path.as_os_str()))
    }

    fn details(&self) -> (String, Vec<String>) {
        let listed = self
            .list
            .as_ref()
            .and_then(|list| list.entries.get(list.focus).copied());
        let selection = listed.map(TileId::Entry).or(self.state.selection());
        if let Some(tile_id @ TileId::Group(id)) = selection
            && let Some(group) = self.groups.get(&tile_id)
            && let Some(parent) = self.snapshot.entry(id.parent)
        {
            let members = group
                .members
                .iter()
                .filter_map(|id| self.snapshot.entry(*id))
                .collect::<Vec<_>>();
            let path = format!("{} / Other items", self.label(parent.path.as_os_str()));
            let files = members
                .iter()
                .map(|entry| {
                    entry
                        .descendants
                        .files
                        .saturating_add(u64::from(entry.kind == EntryKind::File))
                })
                .fold(0_u64, u64::saturating_add);
            let directories = members
                .iter()
                .map(|entry| {
                    entry
                        .descendants
                        .directories
                        .saturating_add(u64::from(entry.kind == EntryKind::Directory))
                })
                .fold(0_u64, u64::saturating_add);
            let info = vec![
                format!(
                    "Apparent {} | Allocated {}",
                    bytes(sum_bytes(&members, ByteMetric::Apparent)),
                    bytes(sum_bytes(&members, ByteMetric::Allocated))
                ),
                format!(
                    "{} members | {files} files | {directories} dirs",
                    members.len()
                ),
                format!(
                    "Newest file mtime {} ({})",
                    time(group.age.modified_at),
                    coverage(group.age.coverage)
                ),
            ];
            return (path, info);
        }
        let entry = match selection {
            Some(TileId::Entry(id)) => self.snapshot.entry(id),
            _ => None,
        }
        .unwrap_or_else(|| self.snapshot.entry(self.state.root()).unwrap());
        let mut info = vec![
            format!(
                "App {} | Alloc {}",
                bytes(entry.subtree_bytes.apparent),
                bytes(entry.subtree_bytes.allocated)
            ),
            format!(
                "{} files | {} dirs | {}",
                entry.descendants.files,
                entry.descendants.directories,
                coverage(entry.coverage)
            ),
            format!("Modified {}", time(entry.modified_at)),
            format!("Observed {}", time(entry.observed_at)),
            format!("Created {}", time(entry.created_at)),
        ];
        if entry.observed_bytes != entry.subtree_bytes {
            info.push(format!(
                "Direct app {} | alloc {}",
                bytes(entry.observed_bytes.apparent),
                bytes(entry.observed_bytes.allocated)
            ));
        }
        if entry.kind == EntryKind::Directory
            && let Some(tile) = self.cached.as_ref().and_then(|(_, frame, _)| {
                frame
                    .layout
                    .tiles
                    .iter()
                    .find(|tile| tile.id == TileId::Entry(entry.id))
            })
        {
            info.push(format!(
                "Newest file mtime {} ({})",
                time(tile.age.modified_at),
                coverage(tile.age.coverage)
            ));
        }
        if selection.is_some()
            && listed.is_none()
            && !self.cached.as_ref().is_some_and(|(request, _, visible)| {
                request.root == self.state.root()
                    && selection.is_some_and(|id| visible.rect(id).is_some())
            })
        {
            info.push("Selection outside visible map".into());
        }
        (self.label(entry.path.as_os_str()), info)
    }
}

struct Regions {
    body: Rect,
    map: Rect,
    details: Rect,
    legend: Option<Rect>,
}

impl Regions {
    fn new(area: Rect) -> Self {
        let header = if area.height >= 5 {
            4
        } else if area.height == 4 {
            3
        } else {
            2.min(area.height)
        };
        let height = area.height.saturating_sub(header + 1);
        let body = Rect::new(area.x, area.y + header, area.width, height);
        let (mut map, details) = if area.width >= 78 && height >= 8 {
            let width = area.width - 34;
            (
                Rect::new(body.x, body.y, width, height),
                Rect::new(body.x + width + 1, body.y, 33, height),
            )
        } else if area.width >= 16 && height >= 5 {
            let details_height = if height >= 9 { 4 } else { 3 };
            let map_height = height - details_height;
            (
                Rect::new(body.x, body.y, body.width, map_height),
                Rect::new(body.x, body.y + map_height, body.width, details_height),
            )
        } else {
            (Rect::default(), body)
        };
        let legend = (map.width >= 39 && map.height >= 4).then(|| row(map, map.height - 1));
        if legend.is_some() {
            map.height -= 1;
        }
        Self {
            body,
            map,
            details,
            legend,
        }
    }
}

#[derive(Clone, Copy)]
struct Colors {
    base: Style,
    panel: Style,
    focus: Style,
    theme: Theme,
}

impl Colors {
    fn new(theme: Theme) -> Self {
        let (foreground, canvas, panel) = match theme {
            Theme::Dark => (
                Color::Rgb(237, 243, 255),
                Color::Rgb(13, 20, 32),
                Color::Rgb(24, 35, 53),
            ),
            Theme::Light => (
                Color::Rgb(19, 36, 61),
                Color::Rgb(247, 249, 253),
                Color::Rgb(231, 238, 248),
            ),
            Theme::Monochrome => (Color::Reset, Color::Reset, Color::Reset),
        };
        let base = Style::new().fg(foreground).bg(canvas);
        Self {
            base,
            panel: base.bg(panel),
            focus: base.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            theme,
        }
    }

    fn tile(self, role: StyleRole) -> Style {
        match (self.theme, role) {
            (Theme::Monochrome, _) => self.panel,
            (theme, StyleRole::SiblingGroup(id)) => {
                const DARK: [(u8, u8, u8); 5] = [
                    (99, 205, 193),
                    (132, 182, 240),
                    (186, 160, 241),
                    (201, 223, 120),
                    (238, 192, 138),
                ];
                const LIGHT: [(u8, u8, u8); 5] = [
                    (0, 115, 104),
                    (32, 91, 155),
                    (104, 69, 159),
                    (83, 106, 12),
                    (132, 80, 28),
                ];
                let swatches = if theme == Theme::Dark { DARK } else { LIGHT };
                let (r, g, b) = swatches[(id.0 % swatches.len() as u64) as usize];
                self.panel.fg(Color::Rgb(r, g, b))
            }
            _ => self.panel,
        }
    }
}

fn draw_list(
    buf: &mut Buffer,
    area: Rect,
    list: &EntryList,
    snapshot: &Snapshot,
    name: impl Fn(&Entry) -> String,
    colors: Colors,
    painted: &mut Painted,
) {
    text(
        buf,
        row(area, 0),
        format!("{} ({})", list.title, list.entries.len()),
        colors.panel,
    );
    let rows = usize::from(area.height.saturating_sub(1));
    let offset = list.focus.saturating_sub(rows.saturating_sub(1));
    for (index, id) in list.entries.iter().enumerate().skip(offset).take(rows) {
        let entry = snapshot.entry(*id).unwrap();
        let rect = row(area, (index - offset + 1) as u16);
        let active = index == list.focus;
        let prefix = if active { ">" } else { " " };
        let open = if entry.kind == EntryKind::Directory {
            " [Open]"
        } else {
            ""
        };
        text(
            buf,
            rect,
            format!("{prefix} {}{open}", name(entry)),
            if active { colors.focus } else { colors.panel },
        );
        painted.rows.push((rect, *id));
        if active && entry.kind == EntryKind::Directory && rect.width >= 8 {
            let button = Rect::new(rect.right() - 8, rect.y, 8, 1);
            blank(buf, button, colors.focus);
            text(buf, button, "[ Open ]", colors.focus);
            painted.open = Some((button, TileId::Entry(*id)));
        }
    }
}

fn sum_bytes(entries: &[&Entry], metric: ByteMetric) -> Bytes {
    let mut sum = 0_u64;
    let mut known = false;
    let mut partial = false;
    for entry in entries {
        match entry.subtree_bytes.get(metric) {
            Bytes::Known(n) => {
                known = true;
                sum = sum.saturating_add(n);
            }
            Bytes::Partial(n) => {
                known = true;
                partial = true;
                sum = sum.saturating_add(n);
            }
            Bytes::Unknown => partial = true,
        }
    }
    match (known, partial) {
        (false, _) => Bytes::Unknown,
        (true, true) => Bytes::Partial(sum),
        (true, false) => Bytes::Known(sum),
    }
}

fn safe(input: &OsStr, glyphs: Glyphs) -> String {
    use std::fmt::Write;
    let mut output = String::new();
    for chunk in input.as_encoded_bytes().utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch == '\\'
                || ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                || (glyphs == Glyphs::Ascii && !ch.is_ascii())
            {
                output.extend(ch.escape_default());
            } else {
                output.push(ch);
            }
        }
        for byte in chunk.invalid() {
            write!(output, "\\x{byte:02x}").unwrap();
        }
    }
    output
}

fn bytes(bytes: Bytes) -> String {
    match bytes {
        Bytes::Known(value) => format!("{value} B"),
        Bytes::Partial(value) => format!("{value} B partial"),
        Bytes::Unknown => "unavailable".into(),
    }
}

fn metric_name(metric: ByteMetric) -> &'static str {
    match metric {
        ByteMetric::Apparent => "Apparent bytes",
        ByteMetric::Allocated => "Allocated bytes",
    }
}

fn coverage(coverage: Coverage) -> &'static str {
    match coverage {
        Coverage::Complete => "complete",
        Coverage::Partial => "partial",
        Coverage::Unobserved => "unobserved",
    }
}

fn time(value: Option<SystemTime>) -> String {
    value.map_or_else(
        || "unavailable".into(),
        |value| format!("{} UTC epoch s", epoch_seconds(value)),
    )
}

fn epoch_seconds(value: SystemTime) -> String {
    match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().to_string(),
        Err(error) => format!("-{}", error.duration().as_secs()),
    }
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(offset),
        area.width,
        u16::from(offset < area.height),
    )
}

pub(super) fn cell_rect(area: Rect) -> CellRect {
    CellRect {
        left: area.left(),
        top: area.top(),
        right: area.right(),
        bottom: area.bottom(),
    }
}

fn rect(area: CellRect) -> Rect {
    Rect::new(
        area.left,
        area.top,
        area.right - area.left,
        area.bottom - area.top,
    )
}

pub(super) fn map_pane(area: Rect) -> Rect {
    Regions::new(area).map
}

fn blank(buf: &mut Buffer, area: Rect, style: Style) {
    for x in area.left()..area.right() {
        buf[(x, area.y)].reset();
        buf[(x, area.y)].set_style(style);
    }
}

fn text(buf: &mut Buffer, area: Rect, value: impl Into<Line<'static>>, style: Style) {
    value.into().style(style).render(area, buf);
}

fn path_header(buf: &mut Buffer, area: Rect, prefix: &'static str, path: &str, style: Style) {
    if area.is_empty() {
        return;
    }
    let label = Line::from(path);
    if prefix.len() + label.width() <= usize::from(area.width) {
        Line::from(vec![Span::raw(prefix), Span::raw(path)])
            .style(style)
            .render(area, buf);
        return;
    }
    let prefix = format!("{prefix}...");
    text(buf, area, prefix.clone(), style);
    let width = area.width.saturating_sub(prefix.len() as u16);
    if width != 0 {
        label
            .right_aligned()
            .style(style)
            .render(Rect::new(area.right() - width, area.y, width, 1), buf);
    }
}
