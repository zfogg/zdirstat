//! Reusable, centered modal messages for terminal views.
use super::input::{Context, Input, KeyboardShortcutTextColorized};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap},
};

pub(super) struct PopupBox {
    pub title: &'static str,
    pub message: &'static str,
    pub warning: bool,
}

impl PopupBox {
    pub fn draw(&self, area: Rect, buf: &mut Buffer) {
        let width = area.width.min(68);
        let height = area.height.min(8);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        Clear.render(popup, buf);
        let color = if self.warning {
            Color::Yellow
        } else {
            Color::Red
        };
        let style = Style::default().fg(color);
        let input = Input::new(false);
        let lines = self
            .message
            .lines()
            .map(|line| {
                if line.contains("Esc") || line.contains("Enter:") {
                    line.colorize_shortcuts(
                        &input,
                        Context::Map,
                        style.add_modifier(Modifier::BOLD),
                    )
                } else {
                    ratatui::text::Line::styled(line.to_owned(), style)
                }
            })
            .collect::<Vec<_>>();
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .title(self.title)
                    .borders(Borders::ALL)
                    .border_style(style.add_modifier(Modifier::BOLD)),
            )
            .render(popup, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn error_popup_has_red_text_and_fits_small_viewports() {
        let popup = PopupBox {
            title: "Error",
            message: "Deletion disabled",
            warning: false,
        };
        let area = Rect::new(0, 0, 30, 6);
        let mut buffer = Buffer::empty(area);
        popup.draw(area, &mut buffer);
        assert!(
            buffer
                .content()
                .iter()
                .any(|cell| cell.symbol() == "D" && cell.fg == Color::Red)
        );
        let tiny = Rect::new(0, 0, 1, 1);
        popup.draw(tiny, &mut Buffer::empty(tiny));
    }
}
