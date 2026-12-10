use crossterm::event::{Event, KeyEventKind, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Widget},
};

use super::{
    Action, Context, Direction, Group, Input, KeyboardShortcutTextColorized, Shortcut, TOGGLE_HELP,
    normalize,
};
use crate::tui::Outcome;
use crate::{operation_metrics::Count, telemetry::KeyValue};

static MODALS: Count = Count::new("zdirstat.tui.modals", "{transition}");

/// A modal layered over the current view. The owner keeps its focus and draft
/// in place and continues drawing/applying data updates underneath.
#[derive(Default)]
pub struct ShortcutHelp {
    open: bool,
    scroll: usize,
    page: usize,
    limit: usize,
    key_style: Style,
    area: Rect,
}

impl ShortcutHelp {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_key_style(&mut self, style: Style) {
        self.key_style = style;
    }

    /// Return Some when the modal consumes this event. Route data revisions
    /// independently and continue normal terminal size handling on resize.
    pub fn event(&mut self, input: &mut Input, event: &Event, context: Context) -> Option<Outcome> {
        if !self.open {
            if let Event::Key(key) = event
                && !input.quote_next
                && normalize(*key).is_some_and(|key| {
                    key.kind == KeyEventKind::Press && TOGGLE_HELP.regular.matches(key)
                })
                && input.resolve(*key, context) == Some(Action::ToggleHelp)
            {
                self.open = true;
                MODALS.add(
                    1,
                    &[
                        KeyValue::new("tui.modal", "help"),
                        KeyValue::new("tui.transition", "open"),
                    ],
                );
                self.scroll = 0;
                self.area = Rect::default();
                input.clear();
                return Some(Outcome::Redraw);
            }
            return None;
        }

        let action = match event {
            Event::Key(key) => input.resolve(*key, Context::Help),
            Event::Mouse(mouse) if self.area.contains(Position::new(mouse.column, mouse.row)) => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => Some(Action::Move(Direction::Up)),
                    MouseEventKind::ScrollDown => Some(Action::Move(Direction::Down)),
                    _ => None,
                }
            }
            Event::FocusLost | Event::Paste(_) => {
                input.clear();
                None
            }
            Event::Resize(_, _) => {
                self.area = Rect::default();
                return Some(Outcome::Redraw);
            }
            _ => None,
        };
        let before = self.scroll;
        match action {
            Some(Action::ToggleHelp | Action::Escape) => {
                self.open = false;
                MODALS.add(
                    1,
                    &[
                        KeyValue::new("tui.modal", "help"),
                        KeyValue::new("tui.transition", "close"),
                    ],
                );
                input.clear();
                return Some(Outcome::Redraw);
            }
            Some(Action::Move(Direction::Up)) => self.scroll = self.scroll.saturating_sub(1),
            Some(Action::Move(Direction::Down)) => self.scroll = (self.scroll + 1).min(self.limit),
            Some(Action::PageUp) => self.scroll = self.scroll.saturating_sub(self.page),
            Some(Action::PageDown) => self.scroll = (self.scroll + self.page).min(self.limit),
            Some(Action::First) => self.scroll = 0,
            Some(Action::Last) => self.scroll = self.limit,
            _ => {}
        }
        Some(if self.scroll == before {
            Outcome::Wait
        } else {
            Outcome::Redraw
        })
    }

    pub fn draw(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        panel: Style,
        input: &Input,
        context: Context,
    ) {
        if !self.open {
            return;
        }
        self.area = area;
        if area.is_empty() {
            return;
        }
        let body = Rect::new(area.x, area.y, area.width, area.height - 1);
        let footer = Rect::new(area.x, body.bottom(), area.width, 1);
        let close = input.key_label(Context::Help, Action::Escape);
        let toggle = input.key_label(Context::Help, Action::ToggleHelp);
        let key_style = self.key_style.add_modifier(Modifier::BOLD);
        let rows = help_lines(input, context, usize::from(area.width), key_style);
        self.page = usize::from(body.height);
        self.limit = rows.len().saturating_sub(self.page);
        self.scroll = self.scroll.min(self.limit);
        Clear.render(area, buf);
        Paragraph::new(
            rows.iter()
                .skip(self.scroll)
                .take(self.page)
                .cloned()
                .collect::<Vec<_>>(),
        )
        .style(panel)
        .render(body, buf);
        let hint = if area.width >= 32 {
            format!("{toggle} / {close} Close help   ↑/↓ Scroll")
        } else {
            format!("{toggle}/{close} Close help")
        };
        Paragraph::new(hint.colorize_shortcuts(input, Context::Help, key_style))
            .style(panel)
            .render(footer, buf);
    }
}

fn help_lines(
    input: &Input,
    context: Context,
    width: usize,
    key_style: Style,
) -> Vec<Line<'static>> {
    let mut groups: Vec<(Group, Vec<Shortcut>)> = Vec::new();
    let modal_controls = input.shortcuts(Context::Help).filter_map(|mut row| {
        row.label = match row.action {
            Action::Escape => "Close help",
            Action::Move(Direction::Up) => "Scroll help up",
            Action::Move(Direction::Down) => "Scroll help down",
            Action::PageUp => "Help page up",
            Action::PageDown => "Help page down",
            Action::First => "Top of help",
            Action::Last => "Bottom of help",
            _ => return None,
        };
        row.group = Group::Help;
        Some(row)
    });
    for shortcut in input.shortcuts(context).chain(modal_controls) {
        if let Some((_, actions)) = groups
            .iter_mut()
            .find(|(group, _)| *group == shortcut.group)
        {
            actions.push(shortcut);
        } else {
            groups.push((shortcut.group, vec![shortcut]));
        }
    }
    let columns = if width >= 76 {
        groups.len().div_ceil(2)
    } else {
        1
    };
    let mut lines = vec![Line::raw("Keyboard shortcuts").bold()];
    for band in groups.chunks(columns) {
        let column_width = (width - 2 * (band.len() - 1)) / band.len();
        let tables: Vec<_> = band
            .iter()
            .map(|(group, rows)| table(*group, rows, column_width, input.vim(), key_style))
            .collect();
        let height = tables.iter().map(Vec::len).max().unwrap_or(0);
        lines.push(Line::default());
        for row in 0..height {
            let mut spans = Vec::new();
            for (index, table) in tables.iter().enumerate() {
                let mut line = table.get(row).cloned().unwrap_or_default();
                if index + 1 < tables.len() {
                    line.spans.push(Span::raw(
                        " ".repeat(column_width.saturating_sub(line.width()) + 2),
                    ));
                }
                spans.extend(line.spans);
            }
            lines.push(Line::from(spans));
        }
    }
    lines
}

fn table(
    group: Group,
    rows: &[Shortcut],
    width: usize,
    vim: bool,
    key_style: Style,
) -> Vec<Line<'static>> {
    let key_width = rows
        .iter()
        .map(|row| row.key.len())
        .max()
        .unwrap_or(3)
        .max(3);
    let vim_width = rows
        .iter()
        .map(|row| row.vim.len())
        .max()
        .unwrap_or(3)
        .max(3);
    let prefix = |key: &str, alias: &str| {
        if vim {
            format!("{key:<key_width$}  {alias:<vim_width$}  ")
        } else {
            format!("{key:<key_width$}  ")
        }
    };
    let header = prefix("Key", "Vim");
    let mut lines = vec![
        Line::from(Span::raw(group.label()).bold()),
        Line::raw(format!("{header}Action")),
    ];
    let label_width = width.saturating_sub(header.len()).max(1);
    for row in rows {
        let mut start = vec![
            Span::styled(row.key.to_owned(), key_style),
            Span::raw(" ".repeat(key_width.saturating_sub(row.key.len()) + 2)),
        ];
        if vim {
            start.push(Span::styled(row.vim.to_owned(), key_style));
            start.push(Span::raw(
                " ".repeat(vim_width.saturating_sub(row.vim.len()) + 2),
            ));
        }
        let mut label = String::new();
        for word in row.label.split_whitespace() {
            if !label.is_empty() && label.len() + 1 + word.len() > label_width {
                start.push(Span::raw(std::mem::take(&mut label)));
                lines.push(Line::from(std::mem::take(&mut start)));
                start.push(Span::raw(" ".repeat(header.len())));
            }
            if !label.is_empty() {
                label.push(' ');
            }
            label.push_str(word);
        }
        start.push(Span::raw(label));
        lines.push(Line::from(start));
    }
    lines
}
