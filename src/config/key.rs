use std::{fmt, str::FromStr};

use toml_edit::Value;

use super::Error;

/// A decoded configuration path. Arrays are values, so no numeric indexing is implied.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct KeyPath(pub(super) Vec<String>);

fn bare(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')
}

impl KeyPath {
    pub fn segments(&self) -> &[String] {
        &self.0
    }

    pub(super) fn vim() -> Self {
        Self(vec!["vimBindings".into()])
    }

    pub(super) fn vim_alias() -> Self {
        Self(vec!["tui".into(), "vim_keys".into()])
    }

    pub(super) fn canonical(self) -> Self {
        if self == Self::vim_alias() {
            Self::vim()
        } else {
            self
        }
    }
}

impl FromStr for KeyPath {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        let bytes = input.as_bytes();
        let mut pos = 0;
        let mut parts = Vec::new();
        let invalid = |position: usize, reason: &str| {
            Error::message(format!(
                "Invalid key at byte {}: {reason}. Use a path like profiles.\"build cache\".roots or profiles.cache\\.ci.enabled",
                position + 1,
            ))
        };
        loop {
            let start = pos;
            let mut part = String::new();
            if bytes.get(pos) == Some(&b'"') {
                pos += 1;
                loop {
                    match bytes.get(pos) {
                        Some(b'\\') if pos + 1 < bytes.len() => pos += 2,
                        Some(b'"') => {
                            pos += 1;
                            break;
                        }
                        Some(_) => pos += 1,
                        None => return Err(invalid(start, "unterminated quoted segment")),
                    }
                }
                // Parse only after finding its boundary. TOML handles Unicode escapes and
                // rejects invalid string characters, including literal newlines.
                let decoded: Value =
                    input[start..pos]
                        .parse()
                        .map_err(|error: toml_edit::TomlError| {
                            invalid(
                                start + error.span().map_or(0, |span| span.start),
                                "invalid quoted segment",
                            )
                        })?;
                part.push_str(decoded.as_str().expect("quoted TOML string"));
            } else {
                while let Some(&byte) = bytes.get(pos) {
                    match byte {
                        b'.' => break,
                        b'\\' if bytes.get(pos + 1) == Some(&b'.') => {
                            part.push('.');
                            pos += 2;
                        }
                        b'\\' => return Err(invalid(pos, "only \\. is a valid bare escape")),
                        c if bare(c) => {
                            part.push(char::from(c));
                            pos += 1;
                        }
                        _ => return Err(invalid(pos, "quote this segment")),
                    }
                }
                if start == pos {
                    return Err(invalid(pos, "expected a segment"));
                }
            }
            parts.push(part);
            match bytes.get(pos) {
                None => return Ok(Self(parts)),
                Some(b'.') => pos += 1,
                Some(_) => return Err(invalid(pos, "expected a dot between segments")),
            }
        }
    }
}

impl fmt::Display for KeyPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, segment) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(".")?;
            }
            if !segment.is_empty() && segment.bytes().all(|c| bare(c) || c == b'.') {
                f.write_str(&segment.replace('.', "\\."))?;
            } else {
                f.write_str("\"")?;
                for character in segment.chars() {
                    match character {
                        '"' => f.write_str("\\\"")?,
                        '\\' => f.write_str("\\\\")?,
                        c if c.is_control() => write!(f, "\\u{:04X}", u32::from(c))?,
                        c => write!(f, "{c}")?,
                    }
                }
                f.write_str("\"")?;
            }
        }
        Ok(())
    }
}
