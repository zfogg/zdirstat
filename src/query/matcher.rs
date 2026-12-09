use std::{borrow::Cow, path::Path};

use super::{Case, Error, Field, Match, Query, View};

pub(super) struct Matcher {
    view: View,
    field: Field,
    folding: bool,
    name: Needle,
    path: Needle,
}

enum Needle {
    Literal(Vec<u8>),
    Pattern(Vec<Token>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token {
    Many,
    One,
    Literal(u32),
}

impl Matcher {
    pub(super) fn new(query: &Query) -> Result<Self, Error> {
        if query.text.len() > 4096 {
            return Err(Error::Invalid("query text exceeds 4096 encoded bytes"));
        }
        if query.view == View::Locate && query.text.is_empty() {
            return Err(Error::Invalid("locate requires a name, path or pattern"));
        }
        if query.view == View::List && !query.text.is_empty() {
            return Err(Error::Invalid(
                "list takes filters; use search or locate for query text",
            ));
        }
        let folding = match query.filters.case {
            Case::Platform => cfg!(windows),
            Case::Sensitive => false,
            Case::Insensitive => true,
        };
        let compile = |path: bool| {
            if query.filters.pattern {
                let text = query
                    .text
                    .to_str()
                    .ok_or(Error::Invalid("patterns require Unicode"))?;
                pattern(text, folding).map(Needle::Pattern)
            } else {
                Ok(Needle::Literal(
                    normalize(query.text.as_encoded_bytes(), folding, path).into_owned(),
                ))
            }
        };
        Ok(Self {
            view: query.view,
            field: query.filters.field,
            folding,
            name: compile(false)?,
            path: compile(true)?,
        })
    }

    pub(super) fn matches(&self, entry: &Path, root: &Path) -> Option<Match> {
        if self.view == View::List || matches!(&self.name, Needle::Literal(text) if text.is_empty())
        {
            return Some(Match::Listed);
        }
        let name = (self.field != Field::Path)
            .then(|| {
                let name = entry.file_name().unwrap_or(entry.as_os_str());
                self.test(&self.name, name.as_encoded_bytes(), false)
            })
            .flatten()
            .map(|matched| match matched {
                Found::Exact => Match::ExactName,
                Found::Substring => Match::Name,
                Found::Pattern => Match::PatternName,
            });
        let path = (self.field != Field::Name)
            .then(|| {
                let absolute = self.test(&self.path, entry.as_os_str().as_encoded_bytes(), true);
                let simplified = dunce::simplified(entry);
                let alternate = (simplified != entry)
                    .then(|| self.test(&self.path, simplified.as_os_str().as_encoded_bytes(), true))
                    .flatten();
                let relative = entry.strip_prefix(root).ok().and_then(|relative| {
                    self.test(&self.path, relative.as_os_str().as_encoded_bytes(), true)
                });
                [absolute, alternate, relative].into_iter().flatten().min()
            })
            .flatten()
            .map(|matched| match matched {
                Found::Exact => Match::ExactPath,
                Found::Substring => Match::Path,
                Found::Pattern => Match::PatternPath,
            });
        [name, path].into_iter().flatten().min()
    }

    fn test(&self, needle: &Needle, bytes: &[u8], path: bool) -> Option<Found> {
        let text = normalize(bytes, self.folding, path);
        match needle {
            Needle::Literal(needle) if text.as_ref() == needle => Some(Found::Exact),
            Needle::Literal(needle)
                if self.view == View::Search
                    && !needle.is_empty()
                    && text.windows(needle.len()).any(|part| part == needle) =>
            {
                Some(Found::Substring)
            }
            Needle::Pattern(tokens) if glob(tokens, &units(&text)) => Some(Found::Pattern),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Found {
    Exact,
    Substring,
    Pattern,
}

fn normalize(bytes: &[u8], folding: bool, path: bool) -> Cow<'_, [u8]> {
    let separators = cfg!(windows) && path && bytes.contains(&b'\\');
    let lowercase = if bytes.is_ascii() {
        folding && bytes.iter().any(u8::is_ascii_uppercase)
    } else {
        folding
    };
    if !lowercase && !separators {
        return Cow::Borrowed(bytes);
    }
    let mut result = Vec::with_capacity(bytes.len());
    if lowercase {
        for chunk in bytes.utf8_chunks() {
            for character in chunk.valid().chars().flat_map(char::to_lowercase) {
                result.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
            }
            result.extend_from_slice(chunk.invalid());
        }
    } else {
        result.extend_from_slice(bytes);
    }
    if separators {
        for byte in &mut result {
            if *byte == b'\\' {
                *byte = b'/';
            }
        }
    }
    Cow::Owned(result)
}

fn pattern(text: &str, folding: bool) -> Result<Vec<Token>, Error> {
    let mut chars = text.chars();
    let mut tokens = Vec::new();
    while let Some(character) = chars.next() {
        let literal = match character {
            '*' => {
                if tokens.last() != Some(&Token::Many) {
                    tokens.push(Token::Many);
                }
                continue;
            }
            '?' => {
                tokens.push(Token::One);
                continue;
            }
            '\\' => chars
                .next()
                .ok_or(Error::Invalid("pattern ends in an escape"))?,
            character => character,
        };
        if folding {
            tokens.extend(literal.to_lowercase().map(|ch| Token::Literal(ch as u32)));
        } else {
            tokens.push(Token::Literal(literal as u32));
        }
    }
    Ok(tokens)
}

fn units(bytes: &[u8]) -> Vec<u32> {
    bytes
        .utf8_chunks()
        .flat_map(|chunk| {
            chunk
                .valid()
                .chars()
                .map(|character| character as u32)
                .chain(
                    chunk
                        .invalid()
                        .iter()
                        .map(|&byte| 0x110000 + u32::from(byte)),
                )
        })
        .collect()
}

fn glob(pattern: &[Token], text: &[u32]) -> bool {
    let (mut token, mut character) = (0, 0);
    let mut retry = None;
    while let Some(&current) = text.get(character) {
        match pattern.get(token) {
            Some(Token::Many) => {
                token += 1;
                retry = Some((token, character));
            }
            Some(Token::One) => {
                token += 1;
                character += 1;
            }
            Some(Token::Literal(value)) if *value == current => {
                token += 1;
                character += 1;
            }
            _ => {
                let Some((after_star, previous)) = retry.as_mut() else {
                    return false;
                };
                *previous += 1;
                token = *after_star;
                character = *previous;
            }
        }
    }
    pattern[token..].iter().all(|token| *token == Token::Many)
}
