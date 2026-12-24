use std::{borrow::Cow, collections::HashMap, ffi::OsStr, fmt::Write};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{
    AgeBand, AgeSource, CellRect, CellTile, Layout, LayoutRect, StyleRole, TerminalFrame, TileId,
    Treemap,
};
use crate::snapshot::{
    ARCHIVE_METRIC_LABEL, ByteMetric, Bytes, Entry, EntryId, Snapshot, SnapshotTimes,
};

/// Data needed to label a map, including whether its unknown count is complete.
pub trait MapView {
    fn entry(&self, id: EntryId) -> Option<&Entry>;
    fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a std::path::Path;
    fn reference_at(&self) -> std::time::SystemTime;
    fn archive_bytes(&self) -> Option<u64>;
    fn unknown_count(&self, layout: &Layout) -> Option<usize>;
}

impl MapView for Snapshot {
    fn entry(&self, id: EntryId) -> Option<&Entry> {
        Snapshot::entry(self, id)
    }
    fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a std::path::Path {
        Snapshot::display_path(self, entry)
    }
    fn reference_at(&self) -> std::time::SystemTime {
        self.times().reference_at
    }
    fn archive_bytes(&self) -> Option<u64> {
        self.archive().map(|archive| archive.container_bytes())
    }
    fn unknown_count(&self, layout: &Layout) -> Option<usize> {
        Some(layout.entries_without_bytes(self).count())
    }
}

impl MapView for super::PagedTreeLayout {
    fn entry(&self, id: EntryId) -> Option<&Entry> {
        self.entries.get(&id).map(|row| &row.entry)
    }
    fn display_path<'a>(&'a self, entry: &'a Entry) -> &'a std::path::Path {
        &entry.path
    }
    fn reference_at(&self) -> std::time::SystemTime {
        self.reference_at
    }
    fn archive_bytes(&self) -> Option<u64> {
        None
    }
    fn unknown_count(&self, _layout: &Layout) -> Option<usize> {
        self.unknown_count
    }
}

/// Physical geometry normalized to a cell width of one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerminalMetrics {
    cell_height: f64,
}

impl Default for TerminalMetrics {
    fn default() -> Self {
        Self { cell_height: 2.0 }
    }
}

impl TerminalMetrics {
    /// Use a normalized cell-height-to-width ratio supplied by a terminal host.
    pub fn from_cell_aspect(ratio: f64) -> Self {
        if (0.25..=4.0).contains(&ratio) {
            Self { cell_height: ratio }
        } else {
            Self::default()
        }
    }

    /// Omit pixel dimensions when the terminal adapter cannot trust the report.
    pub fn from_viewport(columns: u16, rows: u16, pixels: Option<(u16, u16)>) -> Self {
        if let Some((width, height)) = pixels
            && columns > 0
            && rows > 0
            && width >= columns
            && height >= rows
        {
            let cell_width = f64::from(width) / f64::from(columns);
            let cell_height = f64::from(height) / f64::from(rows);
            return Self::from_cell_aspect(cell_height / cell_width);
        }
        Self::default()
    }

    pub fn bounds(self, columns: u16, rows: u16) -> LayoutRect {
        LayoutRect {
            left: 0.0,
            top: 0.0,
            right: f64::from(columns),
            bottom: f64::from(rows) * self.cell_height,
        }
    }

    pub fn treemap(self) -> Treemap {
        Treemap::with_physical_footprint(4.0, 2.0 * self.cell_height)
    }

    pub(crate) fn focused_treemap(self) -> Treemap {
        Treemap::with_physical_footprint(12.0, 4.0 * self.cell_height).one_level()
    }
}

/// Position of the layout's top-left edge in cells, before viewport clipping.
/// A zoom changes the layout bounds. A pan changes only the position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerminalViewport {
    pub clip: CellRect,
    pub origin_column: f64,
    pub origin_row: f64,
}

impl TerminalViewport {
    pub fn new(clip: CellRect) -> Self {
        Self {
            clip,
            origin_column: f64::from(clip.left),
            origin_row: f64::from(clip.top),
        }
    }
}

impl CellRect {
    pub fn width(self) -> u16 {
        self.right.saturating_sub(self.left)
    }

    pub fn height(self) -> u16 {
        self.bottom.saturating_sub(self.top)
    }
}

impl TerminalFrame {
    pub fn quantize(layout: &Layout, metrics: TerminalMetrics, viewport: TerminalViewport) -> Self {
        let clip = viewport.clip;
        if clip.width() == 0
            || clip.height() == 0
            || !viewport.origin_column.is_finite()
            || !viewport.origin_row.is_finite()
        {
            return Self::new(Vec::new());
        }
        let snap =
            |value: f64, start, end| value.round().clamp(f64::from(start), f64::from(end)) as u16;
        let column = |edge| {
            snap(
                (edge - layout.bounds.left) + viewport.origin_column,
                clip.left,
                clip.right,
            )
        };
        let row = |edge| {
            snap(
                (edge - layout.bounds.top) / metrics.cell_height + viewport.origin_row,
                clip.top,
                clip.bottom,
            )
        };
        let tiles = layout
            .tiles
            .iter()
            .filter_map(|tile| {
                let rect = CellRect {
                    left: column(tile.rect.left),
                    right: column(tile.rect.right),
                    top: row(tile.rect.top),
                    bottom: row(tile.rect.bottom),
                };
                (rect.width() > 0 && rect.height() > 0).then_some(CellTile { id: tile.id, rect })
            })
            .collect();
        Self::new(tiles)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyphs {
    Ascii,
    Utf8,
}

const AGE_LABELS: [(AgeBand, &str); 4] = [
    (AgeBand::Recent, "<1d"),
    (AgeBand::Middle, "1d-30d"),
    (AgeBand::Old, ">30d"),
    (AgeBand::Unknown, "unknown"),
];

impl Glyphs {
    pub fn age(self, band: AgeBand) -> &'static str {
        let index = match band {
            AgeBand::Recent => 0,
            AgeBand::Middle => 1,
            AgeBand::Old => 2,
            AgeBand::Unknown => 3,
        };
        let glyphs = match self {
            Self::Ascii => ["#", ":", ".", "?"],
            Self::Utf8 => ["▓", "▒", "░", "·"],
        };
        glyphs[index]
    }

    fn boundary(self, x: u16, y: u16, width: u16, height: u16) -> Option<&'static str> {
        if width < 2 || height < 2 {
            return None;
        }
        let first_x = x == 0;
        let last_x = x + 1 == width;
        let first_y = y == 0;
        let last_y = y + 1 == height;
        Some(match (self, first_x, last_x, first_y, last_y) {
            (Self::Ascii, true, _, true, _)
            | (Self::Ascii, true, _, _, true)
            | (Self::Ascii, _, true, true, _)
            | (Self::Ascii, _, true, _, true) => "+",
            (Self::Utf8, true, _, true, _) => "┌",
            (Self::Utf8, _, true, true, _) => "┐",
            (Self::Utf8, true, _, _, true) => "└",
            (Self::Utf8, _, true, _, true) => "┘",
            (Self::Ascii, _, _, true, _) | (Self::Ascii, _, _, _, true) => "-",
            (Self::Ascii, true, _, _, _) | (Self::Ascii, _, true, _, _) => "|",
            (Self::Utf8, _, _, true, _) | (Self::Utf8, _, _, _, true) => "─",
            (Self::Utf8, true, _, _, _) | (Self::Utf8, _, true, _, _) => "│",
            _ => return None,
        })
    }
}

fn write_escape(output: &mut String, character: char) {
    if character.is_ascii() {
        write!(output, "\\x{:02x}", u32::from(character)).unwrap();
    } else {
        write!(output, "\\u{{{:x}}}", u32::from(character)).unwrap();
    }
}

/// Lossless display spelling of a native label. File identity remains the native path.
pub fn escape_label(name: &OsStr, glyphs: Glyphs) -> String {
    let mut output = String::new();
    for chunk in name.as_encoded_bytes().utf8_chunks() {
        for grapheme in chunk.valid().graphemes(true) {
            let orphan = grapheme.width() == 0;
            for character in grapheme.chars() {
                match character {
                    '\\' => output.push_str("\\\\"),
                    '\n' => output.push_str("\\n"),
                    '\r' => output.push_str("\\r"),
                    '\t' => output.push_str("\\t"),
                    '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' => write_escape(&mut output, character),
                    _ if orphan
                        || character.is_control()
                        || (glyphs == Glyphs::Ascii && !character.is_ascii()) =>
                    {
                        write_escape(&mut output, character);
                    }
                    _ => output.push(character),
                }
            }
        }
        for byte in chunk.invalid() {
            write!(output, "\\x{byte:02x}").unwrap();
        }
    }
    output
}

fn shorten(label: &str, columns: usize, glyphs: Glyphs) -> String {
    let width: usize = label.graphemes(true).map(UnicodeWidthStr::width).sum();
    if width <= columns {
        return label.to_owned();
    }
    if columns == 0 {
        return String::new();
    }
    if columns == 1 {
        return match glyphs {
            Glyphs::Utf8 => "…",
            Glyphs::Ascii => "~",
        }
        .into();
    }
    let mut output = String::new();
    let mut remaining = columns - 1;
    for grapheme in label.graphemes(true) {
        let width = grapheme.width();
        if width > remaining {
            break;
        }
        remaining -= width;
        output.push_str(grapheme);
    }
    output.push(match glyphs {
        Glyphs::Utf8 => '…',
        Glyphs::Ascii => '~',
    });
    output
}

fn bytes_label(bytes: Bytes) -> String {
    crate::util::format::format_compact_byte_measure(bytes, crate::util::format::ByteUnits::Iec)
}

fn metric_name(metric: ByteMetric) -> &'static str {
    match metric {
        ByteMetric::Allocated => "allocated",
        ByteMetric::Apparent => "apparent",
    }
}

/// One painted cell. A wide grapheme occupies a cell followed by one or more
/// empty symbols. An adapter can find the semantic style through the tile ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCell {
    pub tile: Option<TileId>,
    pub symbol: Cow<'static, str>,
    /// Size band for numeric glyphs only; units and partial markers remain unstyled.
    pub size_color: Option<crate::util::format::SizeColor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalText {
    pub glyphs: Glyphs,
}

impl TerminalText {
    pub fn legend(self, requested: ByteMetric, effective: ByteMetric) -> String {
        self.legend_with_area(
            requested,
            AgeSource::default(),
            effective,
            &format!("{} bytes", metric_name(effective)),
        )
    }

    fn legend_with_area(
        self,
        requested: ByteMetric,
        age_source: AgeSource,
        effective: ByteMetric,
        area: &str,
    ) -> String {
        let fallback = if requested != effective {
            " (allocated unavailable)"
        } else {
            ""
        };
        let age_legend = self.age_legend_for(age_source);
        format!(
            "Area: {area}{fallback}\n{age_legend}\n{}",
            age_source.subtree_label()
        )
    }

    pub fn age_legend(self) -> String {
        self.age_legend_for(AgeSource::default())
    }

    pub fn age_legend_for(self, source: AgeSource) -> String {
        let key = AGE_LABELS
            .map(|(band, label)| format!("{} {label}", self.glyphs.age(band)))
            .join("  ");
        format!("{}: {key}", source.short_label())
    }

    /// Paint the same clipped rectangles used for picking. Rows and columns
    /// are relative to the clip, while frame rectangles use absolute cells.
    pub fn paint(
        self,
        snapshot: &dyn MapView,
        layout: &Layout,
        frame: &TerminalFrame,
        clip: CellRect,
    ) -> Vec<Vec<TerminalCell>> {
        self.paint_tile_cells(snapshot, layout, frame, clip, true, false)
    }

    /// Render only map rows, without the export heading or legend. Each row
    /// is independent so an interactive terminal can position it explicitly.
    pub fn render_map_rows_styled(
        self,
        snapshot: &dyn MapView,
        layout: &Layout,
        frame: &TerminalFrame,
        clip: CellRect,
        styles: (
            impl Fn(StyleRole) -> anstyle::Style,
            impl Fn(crate::util::format::SizeColor) -> anstyle::Style,
        ),
    ) -> Vec<String> {
        let (style, size_style) = styles;
        let styles: HashMap<_, _> = layout
            .tiles
            .iter()
            .map(|tile| (tile.id, style(tile.style)))
            .collect();
        self.paint(snapshot, layout, frame, clip)
            .into_iter()
            .map(|row| {
                let mut output = String::new();
                let mut active = anstyle::Style::new();
                for cell in row {
                    let mut next = cell
                        .tile
                        .and_then(|id| styles.get(&id).copied())
                        .unwrap_or_default();
                    if let Some(color) = cell.size_color {
                        let number = size_style(color);
                        if number.get_fg_color().is_some() {
                            next = next
                                .fg_color(number.get_fg_color())
                                .bg_color(number.get_bg_color());
                        }
                    }
                    if active != next {
                        write!(output, "{active:#}{next}").unwrap();
                        active = next;
                    }
                    output.push_str(&cell.symbol);
                }
                write!(output, "{active:#}").unwrap();
                output
            })
            .collect()
    }

    pub(crate) fn paint_tile_cells(
        self,
        snapshot: &dyn MapView,
        layout: &Layout,
        frame: &TerminalFrame,
        clip: CellRect,
        all_age_cells: bool,
        readable_sizes: bool,
    ) -> Vec<Vec<TerminalCell>> {
        let blank = TerminalCell {
            tile: None,
            symbol: Cow::Borrowed(" "),
            size_color: None,
        };
        let mut rows = vec![vec![blank; usize::from(clip.width())]; usize::from(clip.height())];
        let tiles: HashMap<_, _> = layout.tiles.iter().map(|tile| (tile.id, tile)).collect();
        let visible = frame
            .tiles()
            .iter()
            .filter_map(|cell| {
                let rect = CellRect {
                    left: cell.rect.left.max(clip.left),
                    right: cell.rect.right.min(clip.right),
                    top: cell.rect.top.max(clip.top),
                    bottom: cell.rect.bottom.min(clip.bottom),
                };
                let tile = tiles.get(&cell.id)?;
                (rect.width() > 0 && rect.height() > 0).then_some((tile, rect))
            })
            .collect::<Vec<_>>();
        for (tile, rect) in &visible {
            for row in rect.top..rect.bottom {
                for column in rect.left..rect.right {
                    let symbol = self
                        .glyphs
                        .boundary(
                            column - rect.left,
                            row - rect.top,
                            rect.width(),
                            rect.height(),
                        )
                        .unwrap_or_else(|| {
                            if all_age_cells || row + 2 == rect.bottom && rect.height() >= 4 {
                                self.glyphs.age(tile.age.band)
                            } else {
                                " "
                            }
                        });
                    rows[usize::from(row - clip.top)][usize::from(column - clip.left)] =
                        TerminalCell {
                            tile: Some(tile.id),
                            symbol: Cow::Borrowed(symbol),
                            size_color: None,
                        };
                }
            }
        }
        for (tile, rect) in visible {
            let width = usize::from(rect.width().saturating_sub(2));
            if width == 0 || rect.height() < 3 {
                continue;
            }
            let name = match tile.id {
                TileId::Entry(id) => snapshot.entry(id).map_or_else(String::new, |entry| {
                    let path = snapshot.display_path(entry);
                    let name = path.file_name().unwrap_or(path.as_os_str());
                    escape_label(name, self.glyphs)
                }),
                TileId::Group(_) if readable_sizes => format!("Other ({})", tile.member_count),
                TileId::Group(_) => format!("Other items ({})", tile.member_count),
            };
            let size = if readable_sizes {
                crate::util::format::format_byte_measure(
                    tile.weight,
                    crate::util::format::ByteUnits::Iec,
                )
            } else {
                bytes_label(tile.weight)
            };
            let size = shorten(&size, width, self.glyphs);
            let labels = [(shorten(&name, width, self.glyphs), 1), (size, 2)];
            for (label, offset) in labels {
                if offset >= rect.height() - 1 || label.is_empty() {
                    continue;
                }
                let start = usize::from(rect.left - clip.left + 1);
                let row =
                    &mut rows[usize::from(rect.top - clip.top + offset)][start..start + width];
                if row.iter().any(|cell| cell.tile != Some(tile.id)) {
                    continue;
                }
                for cell in &mut *row {
                    cell.symbol = Cow::Borrowed(" ");
                }
                let mut column = 0;
                for grapheme in label.graphemes(true) {
                    let width = grapheme.width();
                    if width > 0 {
                        row[column].symbol = Cow::Owned(grapheme.to_owned());
                        if offset == 2 && grapheme.chars().all(|c| c.is_ascii_digit() || c == '.') {
                            row[column].size_color = crate::util::format::size_color(tile.weight);
                        }
                        for cell in &mut row[column + 1..column + width] {
                            cell.symbol = Cow::Borrowed("");
                        }
                        column += width;
                    }
                }
            }
        }
        rows
    }

    /// Plain terminal text with root metadata and the snapshot age reference.
    pub fn render(
        self,
        snapshot: &dyn MapView,
        layout: &Layout,
        frame: &TerminalFrame,
        clip: CellRect,
        requested: ByteMetric,
    ) -> String {
        self.render_styled(
            snapshot,
            layout,
            frame,
            clip,
            requested,
            (|_| anstyle::Style::new(), |_| anstyle::Style::new()),
        )
    }

    /// Terminal text with optional ANSI styles from the shared semantic palette.
    pub fn render_styled(
        self,
        snapshot: &dyn MapView,
        layout: &Layout,
        frame: &TerminalFrame,
        clip: CellRect,
        requested: ByteMetric,
        styles: (
            impl Fn(StyleRole) -> anstyle::Style,
            impl Fn(crate::util::format::SizeColor) -> anstyle::Style,
        ),
    ) -> String {
        let (style, size_style) = styles;
        let mut output = String::new();
        let root = snapshot.entry(layout.root);
        if let Some(root) = root {
            let heading = style(StyleRole::Focus);
            writeln!(
                output,
                "{heading}Root: {}{heading:#}",
                crate::util::format::display_path(snapshot.display_path(root), self.glyphs)
            )
            .unwrap();
            let sizes = root.subtree_bytes;
            for (label, value) in [("Allocated", sizes.allocated), ("Apparent", sizes.apparent)] {
                let text = bytes_label(value);
                if let Some(color) = crate::util::format::size_color(value) {
                    let split = text
                        .find(|c: char| !c.is_ascii_digit() && c != '.')
                        .unwrap_or(text.len());
                    let ink = size_style(color);
                    writeln!(
                        output,
                        "{label}: {ink}{}{ink:#}{}",
                        &text[..split],
                        &text[split..]
                    )
                    .unwrap();
                } else {
                    writeln!(output, "{label}: {text}").unwrap();
                }
            }
            if let Some(number) = snapshot.archive_bytes() {
                let color = crate::util::format::size_color(Bytes::Known(number)).unwrap();
                let ink = size_style(color);
                writeln!(output, "Container file length: {ink}{number}{ink:#} B",).unwrap();
            }
            writeln!(output, "Coverage: {}", root.coverage.as_str()).unwrap();
            let unknown_count = snapshot.unknown_count(layout);
            if let Some(unknown) = unknown_count
                && unknown > 0
            {
                writeln!(
                    output,
                    "Unknown {} bytes: {unknown} {}",
                    metric_name(layout.metric),
                    if unknown == 1 { "entry" } else { "entries" }
                )
                .unwrap();
            } else if unknown_count.is_none() {
                writeln!(
                    output,
                    "Unknown {} bytes: count unavailable",
                    metric_name(layout.metric)
                )
                .unwrap();
            }
        }
        writeln!(
            output,
            "Snapshot time: {}",
            SnapshotTimes {
                started_at: snapshot.reference_at(),
                finished_at: snapshot.reference_at(),
                reference_at: snapshot.reference_at()
            }
            .format_reference_utc()
        )
        .unwrap();

        let summary = match root.map(|entry| entry.subtree_bytes.get(layout.metric)) {
            None => Some("map root is unavailable"),
            Some(Bytes::Unknown) => Some("no measurements for the selected metric"),
            Some(Bytes::Partial(0)) => Some("no positive measured bytes in the partial total"),
            Some(Bytes::Known(0)) => Some("no bytes to draw for the selected metric"),
            _ if clip.width() == 0 || clip.height() == 0 => Some("map viewport is empty"),
            _ if clip.width() < 4 || clip.height() < 2 => {
                Some("map viewport is too small for tiles")
            }
            _ if frame.tiles().is_empty() => Some("no tiles in the current viewport"),
            _ => None,
        };
        if let Some(reason) = summary {
            writeln!(output, "Map summary: {reason}").unwrap();
            if let Some(root) = root {
                let counts = root.descendants;
                writeln!(
                    output,
                    "Descendants: {} {}, {} {}",
                    counts.files,
                    if counts.files == 1 { "file" } else { "files" },
                    counts.directories,
                    if counts.directories == 1 {
                        "directory"
                    } else {
                        "directories"
                    },
                )
                .unwrap();
            }
        } else {
            for row in
                self.render_map_rows_styled(snapshot, layout, frame, clip, (&style, &size_style))
            {
                writeln!(output, "{row}").unwrap();
            }
        }
        let legend = if snapshot.archive_bytes().is_some() && layout.metric == ByteMetric::Apparent
        {
            self.legend_with_area(
                requested,
                layout.age_source,
                layout.metric,
                ARCHIVE_METRIC_LABEL,
            )
        } else {
            self.legend_with_area(
                requested,
                layout.age_source,
                layout.metric,
                &format!("{} bytes", metric_name(layout.metric)),
            )
        };
        writeln!(output, "{legend}").unwrap();
        if let Some(coverage) = layout.root_age_coverage() {
            writeln!(output, "Age evidence coverage: {}", coverage.as_str()).unwrap();
        }
        output
    }
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    #[test]
    fn map_shortening_uses_the_selected_glyph_mode() {
        assert_eq!(shorten("wide-name", 5, Glyphs::Utf8), "wide…");
        assert_eq!(shorten("wide-name", 5, Glyphs::Ascii), "wide~");
        assert_eq!(shorten("界界界", 5, Glyphs::Utf8), "界界…");
    }
}
