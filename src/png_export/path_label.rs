use std::{ffi::OsStr, fmt::Write};

use unicode_segmentation::UnicodeSegmentation;

/// Reversible display spelling and the boundaries at which it may be clipped.
pub(super) struct PathLabel {
    escaped: String,
    units: Vec<usize>,
}

impl PathLabel {
    pub fn new(name: &OsStr) -> Self {
        let mut label = Self {
            escaped: String::new(),
            units: vec![0],
        };
        if let Some(valid) = name.to_str() {
            label.push_valid(valid);
            return label;
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            for chunk in name.as_bytes().utf8_chunks() {
                label.push_valid(chunk.valid());
                for byte in chunk.invalid() {
                    write!(label.escaped, "\\x{byte:02x}").unwrap();
                    label.end_unit();
                }
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let mut valid = String::new();
            for scalar in char::decode_utf16(name.encode_wide()) {
                match scalar {
                    Ok(ch) => valid.push(ch),
                    Err(error) => {
                        label.push_valid(&valid);
                        valid.clear();
                        write!(label.escaped, "\\u{{{:x}}}", error.unpaired_surrogate()).unwrap();
                        label.end_unit();
                    }
                }
            }
            label.push_valid(&valid);
        }

        #[cfg(not(any(unix, windows)))]
        for byte in name.as_encoded_bytes() {
            write!(label.escaped, "\\x{byte:02x}").unwrap();
            label.end_unit();
        }

        label
    }

    fn push_valid(&mut self, valid: &str) {
        for grapheme in valid.graphemes(true) {
            for ch in grapheme.chars() {
                match ch {
                    '\\' | '\n' | '\r' | '\t' => self.escaped.extend(ch.escape_default()),
                    '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' => self.escaped.extend(ch.escape_unicode()),
                    ch if ch.is_control() => self.escaped.extend(ch.escape_unicode()),
                    ch => self.escaped.push(ch),
                }
            }
            self.end_unit();
        }
    }

    fn end_unit(&mut self) {
        self.units.push(self.escaped.len());
    }

    pub fn units(&self) -> impl Iterator<Item = &str> + Clone {
        self.units
            .windows(2)
            .map(|pair| &self.escaped[pair[0]..pair[1]])
    }

    pub fn into_escaped(self) -> String {
        self.escaped
    }
}
