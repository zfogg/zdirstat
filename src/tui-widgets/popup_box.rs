//! Reusable, centered modal messages for terminal views.
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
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
        let lines = self
            .message
            .lines()
            .map(|line| {
                let mut spans = Vec::new();
                let mut remaining = line;
                while let Some((pos, key)) = ["Enter: ", "Esc: "]
                    .iter()
                    .filter_map(|key| remaining.find(key).map(|pos| (pos, *key)))
                    .min_by_key(|(pos, _)| *pos)
                {
                    spans.push(Span::styled(&remaining[..pos], style));
                    spans.push(Span::styled(key, Style::default().fg(Color::Reset)));
                    remaining = &remaining[pos + key.len()..];
                }
                spans.push(Span::styled(remaining, style));
                Line::from(spans)
            })
            .collect::<Vec<_>>();
        Paragraph::new(Text::from(lines))
            .style(style)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .title(Line::styled(self.title, Style::default().fg(Color::Reset)))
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
