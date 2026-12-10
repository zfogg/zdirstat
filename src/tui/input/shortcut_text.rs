use std::collections::HashSet;

use ratatui::{
    style::Style,
    text::{Line, Span},
};

use super::{Context, Input};

/// Render shortcut hints with colored keys and ordinary descriptive text.
pub trait KeyboardShortcutTextColorized {
    fn colorize_shortcuts(
        &self,
        input: &Input,
        context: Context,
        key_style: Style,
    ) -> Line<'static>;
}

impl KeyboardShortcutTextColorized for str {
    fn colorize_shortcuts(
        &self,
        input: &Input,
        context: Context,
        key_style: Style,
    ) -> Line<'static> {
        let mut keys = HashSet::new();
        for shortcut in input.shortcuts(context) {
            for label in [shortcut.key, shortcut.vim] {
                for key in label.split_whitespace().filter(|key| *key != "/") {
                    keys.insert(key.to_owned());
                    for part in key.split('/') {
                        if !part.is_empty() {
                            keys.insert(part.to_owned());
                        }
                    }
                }
            }
        }
        keys.extend(
            [
                "Esc",
                "Enter",
                "Tab",
                "Up",
                "Down",
                "PgUp",
                "PgDn",
                "↑",
                "↓",
                "/",
                "+/-",
                "Shift+Arrows",
                "Arrows",
                "hjkl",
                "Ctrl+[/]",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        let mut spans = Vec::new();
        let mut previous_key = "";
        for chunk in self.split_inclusive(char::is_whitespace) {
            let token = chunk.trim_end_matches(char::is_whitespace);
            let trailing = &chunk[token.len()..];
            let (word, punctuation) = token
                .strip_suffix(':')
                .map_or((token, ""), |word| (word, ":"));
            let is_key = !word.is_empty()
                && !(word == "/" && !previous_key.is_empty())
                && !(word == "Up" && matches!(previous_key, "Backspace" | "Ctrl+["))
                && (keys.contains(word)
                    || word
                        .split('/')
                        .all(|part| !part.is_empty() && keys.contains(part)));
            spans.push(if is_key {
                Span::styled(word.to_owned(), key_style)
            } else {
                Span::raw(word.to_owned())
            });
            spans.push(Span::raw(format!("{punctuation}{trailing}")));
            previous_key = if is_key { word } else { "" };
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};

    #[test]
    fn colors_only_shortcut_keys_and_keeps_action_text_plain() {
        let input = Input::new(false);
        let area = Rect::new(0, 0, 48, 1);
        let base = Style::default().fg(Color::White).bg(Color::Black);
        let key = Style::default().fg(Color::Cyan);
        let mut buffer = Buffer::empty(area);
        "Enter Confirm    p/t Mode    Esc Cancel"
            .colorize_shortcuts(&input, Context::CleanupReview, key)
            .style(base)
            .render(area, &mut buffer);
        for x in [0, 17, 29] {
            assert_eq!(buffer[(x, 0)].fg, Color::Cyan);
        }
        for x in [6, 21, 33] {
            assert_eq!(buffer[(x, 0)].fg, Color::White);
        }
    }
}
