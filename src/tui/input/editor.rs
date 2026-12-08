use unicode_segmentation::UnicodeSegmentation;

use super::{Action, Direction, Mode};

/// A single-line draft. The caret is a UTF-8 byte offset on a grapheme boundary.
pub struct LineEditor {
    text: String,
    caret: usize,
    mode: Mode,
}

impl LineEditor {
    pub fn new(text: String, vim: bool) -> Self {
        let mut editor = Self {
            caret: text.len(),
            text,
            mode: Mode::Modeless,
        };
        editor.set_vim(vim);
        editor
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn set_vim(&mut self, enabled: bool) {
        self.mode = match (enabled, self.mode) {
            (false, _) => Mode::Modeless,
            (true, Mode::Modeless) => Mode::Normal,
            (true, mode) => mode,
        };
    }

    /// Paste data atomically at the caret without resolving it as key bindings.
    /// Encode line breaks as spaces and omit other terminal control characters.
    pub fn paste(&mut self, text: &str) {
        let text: String = text
            .replace("\r\n", "\n")
            .chars()
            .filter_map(|c| match c {
                '\r' | '\n' | '\t' => Some(' '),
                c if c.is_control() => None,
                c => Some(c),
            })
            .collect();
        self.insert(&text);
    }

    /// Preserve line endings and tabs for multiline values. The caller must
    /// escape those characters when presenting the draft in a single field.
    pub fn paste_literal(&mut self, text: &str) {
        let text: String = text
            .chars()
            .filter(|c| matches!(c, '\r' | '\n' | '\t') || !c.is_control())
            .collect();
        self.insert(&text);
    }

    /// Return true for commands handled by the editor. The parent handles
    /// submission, focus movement, help and Escape outside Insert mode.
    pub fn apply(&mut self, action: Action) -> bool {
        use Action::*;

        match action {
            Move(Direction::Left) => self.caret = self.previous(),
            Move(Direction::Right) => self.caret = self.next(),
            First => self.caret = 0,
            Last => self.caret = self.text.len(),
            WordLeft => {
                let position = self
                    .text
                    .unicode_word_indices()
                    .rev()
                    .find(|(start, _)| *start < self.caret)
                    .map_or(0, |(start, _)| start);
                self.caret = self.boundary_at_or_after(position);
            }
            WordRight => {
                let position = self
                    .text
                    .unicode_word_indices()
                    .find(|(start, _)| *start > self.caret)
                    .map_or(self.text.len(), |(start, _)| start);
                self.caret = self.boundary_at_or_after(position);
            }
            Backspace => self.remove(self.previous(), self.caret),
            DeleteForward => self.remove(self.caret, self.next()),
            InsertChar(c) if !c.is_control() => self.insert(c.encode_utf8(&mut [0; 4])),
            InsertMode if self.mode == Mode::Normal => self.mode = Mode::Insert,
            AppendMode if self.mode == Mode::Normal => {
                self.caret = self.next();
                self.mode = Mode::Insert;
            }
            Escape if self.mode == Mode::Insert => self.mode = Mode::Normal,
            QuoteNext => {}
            _ => return false,
        }
        true
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.caret, text);
        self.caret = self.boundary_at_or_after(self.caret + text.len());
    }

    fn remove(&mut self, start: usize, end: usize) {
        self.text.replace_range(start..end, "");
        self.caret = self.boundary_at_or_after(start);
    }

    fn boundary_at_or_after(&self, position: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find(|(index, _)| *index >= position)
            .map_or(self.text.len(), |(index, _)| index)
    }

    fn previous(&self) -> usize {
        self.text[..self.caret]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.caret
            + self.text[self.caret..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }
}
