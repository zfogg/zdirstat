use std::num::NonZeroU16;

use crossterm::event::Event;
use ratatui::{Frame, layout::Rect, widgets::Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    map::{Glyphs, StyleRole},
    palette::TerminalPalette,
    volumes::Report,
};

use super::{
    Direction, FrameError, Outcome,
    input::{Action, Context, Input, KeyboardShortcutTextColorized, ShortcutHelp},
    terminal::run_volume,
};

pub fn run_volumes(
    report: &Report,
    glyphs: Glyphs,
    palette: TerminalPalette,
    vim: bool,
) -> Result<(), FrameError> {
    run_volumes_at(report, glyphs, palette, vim, NonZeroU16::new(60).unwrap())
}

pub fn run_volumes_at(
    report: &Report,
    glyphs: Glyphs,
    palette: TerminalPalette,
    vim: bool,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    run_volume(
        VolumeView::new(report.lines(glyphs), vim),
        glyphs,
        palette,
        vim,
        fps,
    )
}

pub(super) struct VolumeView {
    input: Input,
    help: ShortcutHelp,
    lines: Vec<String>,
    wrapped: Vec<String>,
    offset: usize,
    width: u16,
    height: usize,
}

impl VolumeView {
    pub fn new(lines: Vec<String>, vim: bool) -> Self {
        Self {
            input: Input::new(vim),
            help: ShortcutHelp::default(),
            lines,
            wrapped: Vec::new(),
            offset: 0,
            width: 0,
            height: 0,
        }
    }

    pub fn event(&mut self, event: &Event) -> Outcome {
        if let Some(outcome) = self.help.event(&mut self.input, event, Context::Volumes) {
            return outcome;
        }
        match event {
            Event::Key(key) => self
                .input
                .resolve(*key, Context::Volumes)
                .map_or(Outcome::Wait, |action| self.apply(action)),
            Event::Resize(..) => Outcome::Redraw,
            Event::FocusLost | Event::Paste(_) => {
                self.input.clear();
                Outcome::Wait
            }
            _ => Outcome::Wait,
        }
    }

    fn apply(&mut self, action: Action) -> Outcome {
        let end = self.wrapped.len().saturating_sub(self.height);
        let next = match action {
            Action::Move(Direction::Up) => self.offset.saturating_sub(1),
            Action::Move(Direction::Down) => self.offset.saturating_add(1).min(end),
            Action::PageUp => self.offset.saturating_sub(self.height),
            Action::PageDown => self.offset.saturating_add(self.height).min(end),
            Action::First => 0,
            Action::Last => end,
            Action::Quit | Action::Escape => return Outcome::Quit,
            _ => return Outcome::Wait,
        };
        if next == self.offset {
            return Outcome::Wait;
        }
        self.offset = next;
        Outcome::Redraw
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, palette: TerminalPalette) {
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
                Paragraph::new("Volumes and disk images").style(palette.shortcut_ratatui()),
                ratatui::layout::Rect { height: 1, ..area },
            );
        }
        if footer != 0 {
            let key = |action| self.input.key_label(Context::Volumes, action);
            let toggle = key(Action::ToggleHelp);
            let exit = key(Action::Escape);
            let up = Action::Move(Direction::Up);
            let down = Action::Move(Direction::Down);
            let mut hint = format!("{toggle} Help");
            let exit_hint = format!(" | {exit} Exit");
            if hint.len() + exit_hint.len() <= usize::from(area.width) {
                hint.push_str(&exit_hint);
            }
            let navigation = format!(" | {}/{} Scroll", key(up), key(down));
            if hint.len() + navigation.len() <= usize::from(area.width) {
                hint.push_str(&navigation);
            }
            let paging = format!(" | {}/{} Page", key(Action::PageUp), key(Action::PageDown));
            if hint.len() + paging.len() <= usize::from(area.width) {
                hint.push_str(&paging);
            }
            frame.render_widget(
                Paragraph::new(hint.colorize_shortcuts(
                    &self.input,
                    Context::Volumes,
                    palette.shortcut_ratatui(),
                ))
                .style(palette.ratatui(StyleRole::Panel)),
                ratatui::layout::Rect {
                    y: area.bottom() - 1,
                    height: 1,
                    ..area
                },
            );
        }
        self.help.set_key_style(palette.shortcut_ratatui());
        self.help.draw(
            area,
            frame.buffer_mut(),
            palette.ratatui(StyleRole::Panel),
            &self.input,
            Context::Volumes,
        );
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
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn volume_help_and_navigation_share_the_effective_vim_bindings() {
        for vim in [false, true] {
            let mut view = VolumeView::new((0..60).map(|n| format!("Volume {n}")).collect(), vim);
            let palette = TerminalPalette {
                theme: Theme::Dark,
                depth: ColorDepth::Monochrome,
            };
            let mut terminal = Terminal::new(TestBackend::new(120, 22)).unwrap();
            terminal
                .draw(|frame| view.draw(frame, frame.area(), palette))
                .unwrap();

            for code in [KeyCode::Down, KeyCode::Char('j')] {
                view.event(&key(code));
            }
            assert_eq!(view.offset, if vim { 2 } else { 1 });
            let offset = view.offset;
            assert_eq!(view.event(&key(KeyCode::Char('?'))), Outcome::Redraw);
            terminal
                .draw(|frame| view.draw(frame, frame.area(), palette))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let screen = (0..22)
                .map(|y| {
                    (0..120)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(screen.contains("Keyboard shortcuts"));
            assert_eq!(screen.contains("Vim"), vim);
            for code in [KeyCode::End, KeyCode::Char('G'), KeyCode::Char('q')] {
                assert_ne!(view.event(&key(code)), Outcome::Quit);
                assert_eq!(view.offset, offset);
            }
            assert_eq!(view.event(&key(KeyCode::Esc)), Outcome::Redraw);
            assert_eq!(view.offset, offset);
            assert_eq!(view.event(&key(KeyCode::Esc)), Outcome::Quit);
        }
    }

    #[test]
    fn scrolls_and_rewraps_with_a_visible_exit_hint() {
        let mut view = VolumeView::new(
            vec![
                "Mounted filesystems".into(),
                "Backing images".into(),
                "Image logical capacity: 128 B".into(),
                "Host allocated: 64 B".into(),
            ],
            false,
        );
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        };
        let mut terminal = Terminal::new(TestBackend::new(55, 5)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area(), palette))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "V");
        assert_eq!(buffer[(0, 4)].symbol(), "?");

        view.event(&key(KeyCode::End));
        terminal
            .draw(|frame| view.draw(frame, frame.area(), palette))
            .unwrap();
        assert_eq!(view.offset, 1);
        assert_eq!(terminal.backend().buffer()[(0, 3)].symbol(), "H");

        let mut narrow = Terminal::new(TestBackend::new(12, 3)).unwrap();
        narrow
            .draw(|frame| view.draw(frame, frame.area(), palette))
            .unwrap();
        view.apply(Action::Last);
        narrow
            .draw(|frame| view.draw(frame, frame.area(), palette))
            .unwrap();
        assert_eq!(narrow.backend().buffer()[(0, 2)].symbol(), "?");
        assert!(view.wrapped.iter().all(|line| line.width() <= 12));
        assert_eq!(view.event(&key(KeyCode::Esc)), Outcome::Quit);
        let modified = Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        assert_eq!(view.event(&modified), Outcome::Wait);
        assert_eq!(wrap("文e\u{301}", 1), vec!["?", "e\u{301}"]);
    }
}
