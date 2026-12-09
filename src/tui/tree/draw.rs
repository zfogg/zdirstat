use std::time::SystemTime;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::Widget,
};

use crate::{
    map::{Glyphs, escape_label},
    query::time,
    snapshot::{ByteMetric, Bytes, EntryId, EntryKind, Snapshot},
};

use super::{TreeRow, TreeState};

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
        let sizes = entry.subtree_bytes;
        vec![
            escape_label(self.snapshot.display_path(entry).as_os_str(), self.glyphs),
            format!("Apparent {}", size(sizes.apparent)),
            format!("Allocated {}", size(sizes.allocated)),
            format!("Modified {}", time(entry.modified_at)),
            format!("Created {}", time(entry.created_at)),
            format!("Coverage {}", entry.coverage.as_str()),
        ]
    }

    fn draw_row(&self, row: TreeRow<'_>, area: Rect, buf: &mut Buffer) {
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
        let icon = match (row.entry.kind, self.glyphs) {
            (EntryKind::Directory, Glyphs::Utf8) => "📁 ",
            (EntryKind::Directory, Glyphs::Ascii) => "[D] ",
            _ => "",
        };
        let path = self.snapshot.display_path(row.entry);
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
        let title = format!(
            "{cursor}{mark}{highlight} {:indent$}{branch} {icon}{name}",
            ""
        );
        write(buf, name_col, &title, style);
        write(
            buf,
            size_col,
            &size(row.entry.subtree_bytes.get(self.state.metric())),
            style,
        );
        write(buf, modified, &column_time(row.entry.modified_at), style);
        write(buf, created, &column_time(row.entry.created_at), style);
        // Wide glyphs reset their continuation cells during text rendering.
        buf.set_style(area, style);
    }
}

impl Widget for TreeWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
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
        let title = format!(
            "{indicator}Tree | {metric} | {}{search}",
            self.state.sort().label()
        );
        write(
            buf,
            Rect::new(area.x, area.y, area.width, 1),
            &title,
            if self.focused { self.focus } else { self.base },
        );
        if area.height < 2 {
            return;
        }
        let heading = Rect::new(area.x, area.y + 1, area.width, 1);
        let (name, size, modified, created) = columns(heading);
        for (rect, label) in [
            (name, "Name"),
            (size, "Size"),
            (modified, "Modified (UTC)"),
            (created, "Created (UTC)"),
        ] {
            write(buf, rect, label, self.base);
        }
        for (offset, row) in self
            .state
            .rows(self.snapshot, Self::row_capacity(area))
            .enumerate()
        {
            let y = area.y + 2 + offset as u16;
            self.draw_row(row, Rect::new(area.x, y, area.width, 1), buf);
        }
    }
}

fn columns(area: Rect) -> (Rect, Rect, Rect, Rect) {
    let size: u16 = if area.width >= 36 { 24 } else { 0 };
    let time: u16 = if area.width >= 78 { 21 } else { 0 };
    let name = area.width - size - 2 * time;
    let at = |offset, width| Rect::new(area.x + offset, area.y, width, area.height);
    (
        at(0, name),
        at(name, size.saturating_sub(1)),
        at(name + size, time.saturating_sub(2)),
        at(name + size + time, time.saturating_sub(2)),
    )
}

fn column_time(value: Option<SystemTime>) -> String {
    let Some(value) = value else {
        return "unknown".into();
    };
    let stamp = time(Some(value));
    stamp
        .split_once('T')
        .and_then(|(day, clock)| clock.get(..8).map(|clock| format!("{day} {clock}")))
        .unwrap_or_else(|| "out of range".into())
}

fn size(value: Bytes) -> String {
    match value {
        Bytes::Known(bytes) => format!("{bytes} B"),
        Bytes::Partial(bytes) => format!("{bytes}+ B"),
        Bytes::Unknown => "unknown".into(),
    }
}

fn write(buf: &mut Buffer, area: Rect, value: &str, style: Style) {
    if !area.is_empty() {
        Line::from(value).style(style).render(area, buf);
    }
}
