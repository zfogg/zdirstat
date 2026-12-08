use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{Frame, widgets::Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    map::{Glyphs, StyleRole},
    palette::TerminalPalette,
    volumes::Report,
};

use super::{FrameError, terminal::with_terminal};

pub fn run_volumes(
    report: &Report,
    glyphs: Glyphs,
    palette: TerminalPalette,
) -> Result<(), FrameError> {
    with_terminal("the volume inspector", false, |terminal| {
        let mut view = View::new(report.lines(glyphs));
        loop {
            terminal.draw(|frame| view.draw(frame, palette))?;
            loop {
                match event::read()? {
                    Event::Resize(..) => break,
                    Event::Key(key) => match action(key) {
                        Some(Action::Close) => return Ok(()),
                        Some(action) => {
                            view.apply(action);
                            break;
                        }
                        None => {}
                    },
                    _ => {}
                }
            }
        }
    })
}

#[derive(Clone, Copy)]
enum Action {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
    Close,
}

// Keep key translation here so the shared actions from #26 can drive the same view.
fn action(key: KeyEvent) -> Option<Action> {
    if key.kind == KeyEventKind::Release || key.modifiers != KeyModifiers::NONE {
        return None;
    }
    Some(match key.code {
        KeyCode::Up => Action::Up,
        KeyCode::Down => Action::Down,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Home => Action::First,
        KeyCode::End => Action::Last,
        KeyCode::Esc | KeyCode::Char('q') => Action::Close,
        _ => return None,
    })
}

struct View {
    lines: Vec<String>,
    wrapped: Vec<String>,
    offset: usize,
    width: u16,
    height: usize,
}

impl View {
    fn new(lines: Vec<String>) -> Self {
        Self {
            lines,
            wrapped: Vec::new(),
            offset: 0,
            width: 0,
            height: 0,
        }
    }

    fn apply(&mut self, action: Action) {
        let end = self.wrapped.len().saturating_sub(self.height);
        self.offset = match action {
            Action::Up => self.offset.saturating_sub(1),
            Action::Down => self.offset.saturating_add(1).min(end),
            Action::PageUp => self.offset.saturating_sub(self.height),
            Action::PageDown => self.offset.saturating_add(self.height).min(end),
            Action::First => 0,
            Action::Last => end,
            Action::Close => self.offset,
        };
    }

    fn draw(&mut self, frame: &mut Frame<'_>, palette: TerminalPalette) {
        let area = frame.area();
        if area.is_empty() {
            return;
        }
        if area.width != self.width {
            self.width = area.width;
            self.wrapped = self
                .lines
                .iter()
                .flat_map(|line| wrap(line, self.width.into()))
                .collect();
        }
        let show_title = area.height >= 3;
        let header = u16::from(show_title);
        let footer = u16::from(area.height >= 2);
        self.height = usize::from(area.height - header - footer);
        self.offset = self
            .offset
            .min(self.wrapped.len().saturating_sub(self.height));
        let mut body = area;
        body.y += header;
        body.height -= header + footer;
        frame.render_widget(
            Paragraph::new(
                self.wrapped
                    .iter()
                    .skip(self.offset)
                    .take(self.height)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            body,
        );
        if show_title {
            frame.render_widget(
                Paragraph::new("Volumes and disk images").style(palette.ratatui(StyleRole::Focus)),
                ratatui::layout::Rect { height: 1, ..area },
            );
        }
        if footer != 0 {
            let hint = if area.width >= 47 {
                "Q Exit | Up/Down Scroll | PgUp/PgDn Page"
            } else {
                "Q Exit | Arrows"
            };
            frame.render_widget(
                Paragraph::new(hint).style(palette.ratatui(StyleRole::Focus)),
                ratatui::layout::Rect {
                    y: area.bottom() - 1,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

fn wrap(line: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut used = 0;
    for item in line.graphemes(true) {
        let columns = item.width();
        if used + columns > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        if columns > width {
            current.push('?');
            used += 1;
        } else {
            current.push_str(item);
            used += columns;
        }
    }
    lines.push(current);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{ColorDepth, Theme};
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn scrolls_and_rewraps_with_a_visible_exit_hint() {
        let mut view = View::new(vec![
            "Mounted filesystems".into(),
            "Backing images".into(),
            "Image logical capacity: 128 B".into(),
            "Host allocated: 64 B".into(),
        ]);
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        };
        let mut terminal = Terminal::new(TestBackend::new(55, 5)).unwrap();
        terminal.draw(|frame| view.draw(frame, palette)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "V");
        assert_eq!(buffer[(0, 4)].symbol(), "Q");

        view.apply(action(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)).unwrap());
        terminal.draw(|frame| view.draw(frame, palette)).unwrap();
        assert_eq!(view.offset, 1);
        assert_eq!(terminal.backend().buffer()[(0, 3)].symbol(), "H");

        let mut narrow = Terminal::new(TestBackend::new(12, 3)).unwrap();
        narrow.draw(|frame| view.draw(frame, palette)).unwrap();
        view.apply(Action::Last);
        narrow.draw(|frame| view.draw(frame, palette)).unwrap();
        assert_eq!(narrow.backend().buffer()[(0, 2)].symbol(), "Q");
        assert!(view.wrapped.iter().all(|line| line.width() <= 12));
        assert!(matches!(
            action(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Action::Close)
        ));
        assert!(action(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL)).is_none());
        assert_eq!(wrap("文e\u{301}", 1), vec!["?", "e\u{301}"]);
    }
}
