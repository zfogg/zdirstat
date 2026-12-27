use std::{path::Path, time::SystemTime};

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    file_type::{EntryIcon, IconColor, IconStyle, ProbePolicy, resolve_entry, resolve_nerd_icon},
    map::{Glyphs, escape_label},
    palette::TerminalPalette,
    snapshot::{ByteMetric, Entry, EntryId, EntryKind, Snapshot},
    util::format::{ByteUnits, format_byte_measure, format_local_timestamp},
};

use super::{TreeRow, TreeState, metrics};

pub struct TreeWidget<'a> {
    pub state: &'a TreeState,
    pub snapshot: &'a Snapshot,
    pub glyphs: Glyphs,
    pub focused: bool,
    pub base: Style,
    pub focus: Style,
    pub marked: &'a dyn Fn(EntryId) -> bool,
    pub highlighted: &'a dyn Fn(EntryId) -> bool,
}

impl TreeWidget<'_> {
    pub fn row_capacity(area: Rect) -> usize {
        usize::from(area.height.saturating_sub(2))
    }

    /// The host can expose all fields in its details overlay at any width.
    pub fn details(&self) -> Vec<String> {
        let Some(entry) = self.state.cursor().and_then(|id| self.snapshot.entry(id)) else {
            return Vec::new();
        };
        let (summary, fields) = entry_details(entry, self.snapshot.times().reference_at);
        let path = escape_label(self.snapshot.display_path(entry).as_os_str(), self.glyphs);
        [path]
            .into_iter()
            .chain(summary)
            .chain([String::new()])
            .chain(fields)
            .collect()
    }

    fn draw_row(
        &self,
        row: TreeRow<'_>,
        area: Rect,
        buf: &mut Buffer,
        reference: SystemTime,
        icon_style: IconStyle,
        palette: Option<TerminalPalette>,
    ) {
        let id = row.entry.id;
        let selected = self.state.cursor() == Some(id);
        let cursor = if selected { '>' } else { ' ' };
        let marked = (self.marked)(id);
        let mark = if marked { '*' } else { ' ' };
        let highlight = if (self.highlighted)(id) { '=' } else { ' ' };
        let branch = match row.entry.kind {
            EntryKind::Directory if row.expanded => '-',
            EntryKind::Directory => '+',
            _ => ' ',
        };
        let path = self.snapshot.display_path(row.entry);
        let (icon, icon_space, icon_color) =
            resolve_row_icon(path, row.entry.kind, row.expanded, self.glyphs, icon_style);
        let name = escape_label(path.file_name().unwrap_or(path.as_os_str()), self.glyphs);
        let style = if marked {
            self.base.add_modifier(Modifier::REVERSED)
        } else if selected && self.focused {
            self.focus.remove_modifier(Modifier::REVERSED)
        } else {
            self.base
        };
        let style = if selected && self.focused {
            style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            style
        };
        let (name_col, size_col, modified, created) = columns(area);
        let indent = row
            .depth
            .saturating_mul(2)
            .min(usize::from(name_col.width.saturating_sub(10)) / 2);
        let prefix = format!("{cursor}{mark}{highlight} {:indent$}{branch} ", "");
        let title = format!("{prefix}{icon}{icon_space}{name}");
        write(buf, name_col, &title, style);
        write(
            buf,
            size_col,
            &format_byte_measure(
                row.entry.subtree_bytes.get(self.state.metric()),
                ByteUnits::Iec,
            ),
            style,
        );
        write_time(buf, modified, row.entry.modified_at, reference, style);
        write_time(buf, created, row.entry.created_at, reference, style);
        // Wide glyphs reset their continuation cells during text rendering.
        buf.set_style(area, style);
        if !(selected && self.focused) && !marked {
            paint_row_icon_style(buf, name_col, &prefix, icon, icon_color, self.base, palette);
        }
    }

    /// Use the frame's reference for all relative ages, including the host details.
    pub fn render_at(&self, area: Rect, buf: &mut Buffer, reference: SystemTime) {
        self.render_with_icons(area, buf, reference, IconStyle::Emoji, None);
    }

    /// Render the tree using the chosen icon style and optional theme palette.
    pub fn render_with_icons(
        &self,
        area: Rect,
        buf: &mut Buffer,
        reference: SystemTime,
        icon_style: IconStyle,
        palette: Option<TerminalPalette>,
    ) {
        if area.is_empty() {
            return;
        }
        let started = metrics::start();
        buf.set_style(area, self.base);
        let indicator = if self.focused { "> " } else { "  " };
        let metric = match self.state.metric() {
            ByteMetric::Apparent => "Apparent",
            ByteMetric::Allocated => "Allocated",
        };
        let query = self.state.query();
        let search = if query.text.is_empty() {
            String::new()
        } else {
            format!(" | {} matches", self.state.match_count())
        };
        let (_, _, modified, _) = columns(area);
        let fallback = if modified.is_empty() {
            " | d Dates"
        } else {
            ""
        };
        let title = format!(
            "{indicator}Tree | {metric} | {}{search}{fallback}",
            self.state.sort().label()
        );
        write(
            buf,
            Rect::new(area.x, area.y, area.width, 1),
            &title,
            if self.focused { self.focus } else { self.base },
        );
        if area.height < 2 {
            metrics::painted(started, 0);
            return;
        }
        let heading = Rect::new(area.x, area.y + 1, area.width, 1);
        let (name, size, modified, created) = columns(heading);
        for (rect, label) in [
            (name, "Name"),
            (size, "Size"),
            (modified, "Modified"),
            (created, "Created"),
        ] {
            write(buf, rect, label, self.base);
        }
        let mut painted = 0;
        for (index, row) in self
            .state
            .rows(self.snapshot, Self::row_capacity(area))
            .enumerate()
        {
            let y = area.y + 2 + index as u16;
            self.draw_row(
                row,
                Rect::new(area.x, y, area.width, 1),
                buf,
                reference,
                icon_style,
                palette,
            );
            painted = index + 1;
        }
        metrics::painted(started, painted);
    }
}

impl Widget for TreeWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.render_at(area, buf, self.snapshot.times().reference_at);
    }
}

/// Tree selection summary and expanded metadata for the map host's details pane.
pub fn entry_details(entry: &Entry, reference: SystemTime) -> (Vec<String>, Vec<String>) {
    let (summary, fields) = entry_detail_fields(entry, reference);
    (summary, fields.into_iter().flatten().collect())
}

pub(in crate::tui) fn entry_detail_fields(
    entry: &Entry,
    reference: SystemTime,
) -> (Vec<String>, Vec<Vec<String>>) {
    let sizes = entry.subtree_bytes;
    let summary = vec![
        format!(
            "Alloc: {}",
            format_byte_measure(sizes.allocated, ByteUnits::Iec)
        ),
        format!(
            "Apparent: {}",
            format_byte_measure(sizes.apparent, ByteUnits::Iec)
        ),
    ];
    let mut fields = Vec::new();
    for (key, timestamp) in [
        ("Modified:", entry.modified_at),
        ("Created:", entry.created_at),
        ("Observed:", entry.observed_at),
    ] {
        let mut lines = Vec::with_capacity(3);
        append_timestamp(&mut lines, key, timestamp, reference);
        fields.push(lines);
    }
    fields.push(vec!["Coverage:".into(), entry.coverage.as_str().into()]);
    (summary, fields)
}

fn append_timestamp(
    fields: &mut Vec<String>,
    key: &str,
    timestamp: Option<SystemTime>,
    reference: SystemTime,
) {
    fields.push(key.into());
    if let Some(stamp) = format_local_timestamp(timestamp, reference) {
        fields.push(stamp.date_time);
        fields.push(stamp.relative_age);
    } else {
        fields.push("unavailable".into());
    }
}

pub(super) fn columns(area: Rect) -> (Rect, Rect, Rect, Rect) {
    const SIZE_SLOT: u16 = 18;
    const TIME_SLOT: u16 = 39;
    const MIN_NAME: u16 = 18;
    let size = if area.width >= MIN_NAME + SIZE_SLOT {
        SIZE_SLOT
    } else {
        0
    };
    let time = if area.width >= MIN_NAME + SIZE_SLOT + 2 * TIME_SLOT {
        TIME_SLOT
    } else {
        0
    };
    let name = area.width - size - 2 * time;
    let at = |offset, width| Rect::new(area.x + offset, area.y, width, area.height);
    (
        at(0, name),
        at(name, size.saturating_sub(1)),
        at(name + size, time.saturating_sub(2)),
        at(name + size + time, time.saturating_sub(2)),
    )
}

pub(super) fn write_time(
    buf: &mut Buffer,
    area: Rect,
    value: Option<SystemTime>,
    reference: SystemTime,
    style: Style,
) {
    if !area.is_empty() {
        let time = format_local_timestamp(value, reference)
            .map_or_else(|| "unavailable".into(), |stamp| stamp.to_string());
        let label = if time.width() <= usize::from(area.width) {
            &time
        } else {
            "d Details"
        };
        write(buf, area, label, style);
    }
}

pub(super) fn resolve_row_icon(
    path: &Path,
    kind: EntryKind,
    expanded: bool,
    glyphs: Glyphs,
    icon_style: IconStyle,
) -> (&'static str, &'static str, Option<IconColor>) {
    match glyphs {
        Glyphs::Ascii => match kind {
            EntryKind::Directory => ("[D]", " ", None),
            _ => ("", "", None),
        },
        Glyphs::Utf8 => match icon_style {
            IconStyle::Emoji => match kind {
                EntryKind::Directory => (EntryIcon::for_directory(expanded).utf8(), " ", None),
                _ => (
                    resolve_entry(path, kind, ProbePolicy::NameOnly).icon.utf8(),
                    " ",
                    None,
                ),
            },
            IconStyle::Nerd => {
                let resolved = resolve_entry(path, kind, ProbePolicy::NameOnly);
                let nerd = resolve_nerd_icon(path, kind, expanded, &resolved);
                (nerd.glyph, " ", Some(nerd.color))
            }
            IconStyle::Ascii => {
                let icon = match kind {
                    EntryKind::Directory => EntryIcon::for_directory(expanded),
                    _ => resolve_entry(path, kind, ProbePolicy::NameOnly).icon,
                };
                (icon.ascii_tag(), " ", Some(IconColor::from(icon)))
            }
        },
    }
}

pub(super) fn paint_row_icon_style(
    buf: &mut Buffer,
    name_col: Rect,
    prefix: &str,
    icon: &str,
    icon_color: Option<IconColor>,
    base: Style,
    palette: Option<TerminalPalette>,
) {
    if name_col.is_empty() || icon.is_empty() {
        return;
    }
    let (Some(color), Some(palette)) = (icon_color, palette) else {
        return;
    };
    let fg_patch = palette.icon_ratatui(color);
    if fg_patch == Style::new() {
        return;
    }
    let prefix_width = prefix.width();
    let icon_width = icon.width();
    let name_width = usize::from(name_col.width);
    if icon_width == 0 || prefix_width >= name_width {
        return;
    }
    let available = name_width - prefix_width;
    if icon.chars().count() == 1 && icon_width > available {
        return;
    }
    let width = icon_width.min(available) as u16;
    let icon_rect = Rect::new(name_col.x + prefix_width as u16, name_col.y, width, 1);
    buf.set_style(icon_rect, base.patch(fg_patch));
}

pub(super) fn write(buf: &mut Buffer, area: Rect, value: &str, style: Style) {
    if !area.is_empty() {
        Line::from(value).style(style).render(area, buf);
    }
}
