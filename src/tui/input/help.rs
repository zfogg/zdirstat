use crossterm::event::{Event, KeyEventKind, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::{Clear, Paragraph, Widget},
};

use super::{Action, Context, Direction, Group, Input, Shortcut, TOGGLE_HELP, normalize};
use crate::tui::Outcome;

/// A modal layered over the current view. The owner keeps its focus and draft
/// in place and continues drawing/applying data updates underneath.
#[derive(Default)]
pub struct ShortcutHelp {
    open: bool,
    scroll: usize,
    page: usize,
    limit: usize,
}

impl ShortcutHelp {
    pub fn is_open(&self) -> bool {
        self.open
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
                self.scroll = 0;
                input.clear();
                return Some(Outcome::Redraw);
            }
            return None;
        }

        let action = match event {
            Event::Key(key) => input.resolve(*key, Context::Help),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => Some(Action::Move(Direction::Up)),
                MouseEventKind::ScrollDown => Some(Action::Move(Direction::Down)),
                _ => None,
            },
            Event::FocusLost => {
                input.clear();
                None
            }
            Event::Resize(_, _) => return Some(Outcome::Redraw),
            _ => None,
        };
        let before = self.scroll;
        match action {
            Some(Action::ToggleHelp | Action::Escape) => {
                self.open = false;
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
        if !self.open || area.is_empty() {
            return;
        }
        let body = Rect::new(area.x, area.y, area.width, area.height - 1);
        let footer = Rect::new(area.x, body.bottom(), area.width, 1);
        let close = input.key_label(Context::Help, Action::Escape);
        let toggle = input.key_label(Context::Help, Action::ToggleHelp);
        let rows = help_lines(input, context, usize::from(area.width));
        self.page = usize::from(body.height);
        self.limit = rows.len().saturating_sub(self.page);
        self.scroll = self.scroll.min(self.limit);
        Clear.render(area, buf);
        Paragraph::new(
            rows.iter()
                .skip(self.scroll)
                .take(self.page)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .style(panel)
        .render(body, buf);
        let hint = if area.width >= 32 {
            format!("{toggle} / {close} Close help   ↑/↓ Scroll")
        } else {
            format!("{toggle}/{close} Close help")
        };
        Paragraph::new(hint).style(panel).render(footer, buf);
    }
}

fn help_lines(input: &Input, context: Context, width: usize) -> Vec<String> {
    let mut groups: Vec<(Group, Vec<Shortcut>)> = Vec::new();
    for shortcut in input.shortcuts(context).chain(
        input
            .shortcuts(Context::Help)
            .filter(|row| matches!(row.action, Action::PageUp | Action::PageDown))
            .map(|mut row| {
                row.group = Group::Global;
                row.label = match row.action {
                    Action::PageUp => "Help page up",
                    _ => "Help page down",
                };
                row
            }),
    ) {
        if let Some((_, actions)) = groups
            .iter_mut()
            .find(|(group, _)| *group == shortcut.group)
        {
            actions.push(shortcut);
        } else {
            groups.push((shortcut.group, vec![shortcut]));
        }
    }
    let columns = if width >= 92 {
        groups.len().div_ceil(2)
    } else {
        1
    };
    let mut lines = vec!["Keyboard shortcuts".to_owned()];
    for band in groups.chunks(columns) {
        let column_width = (width - 2 * (band.len() - 1)) / band.len();
        let tables: Vec<_> = band
            .iter()
            .map(|(group, rows)| table(*group, rows, column_width, input.vim()))
            .collect();
        let height = tables.iter().map(Vec::len).max().unwrap_or(0);
        lines.push(String::new());
        for row in 0..height {
            lines.push(
                tables
                    .iter()
                    .map(|table| {
                        format!(
                            "{:<column_width$}",
                            table.get(row).map_or("", String::as_str)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("  "),
            );
        }
    }
    lines
}

fn table(group: Group, rows: &[Shortcut], width: usize, vim: bool) -> Vec<String> {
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
    let mut lines = vec![group.label().to_owned(), format!("{header}Action")];
    let label_width = width.saturating_sub(header.len()).max(1);
    for row in rows {
        let mut start = prefix(row.key, row.vim);
        let mut label = String::new();
        for word in row.label.split_whitespace() {
            if !label.is_empty() && label.len() + 1 + word.len() > label_width {
                lines.push(format!("{start}{label}"));
                label.clear();
                start = " ".repeat(header.len());
            }
            if !label.is_empty() {
                label.push(' ');
            }
            label.push_str(word);
        }
        lines.push(format!("{start}{label}"));
    }
    lines
}
