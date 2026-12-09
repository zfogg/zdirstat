use std::{path::Path, time::Duration};

use super::{Case, Error, Field, Hit, Sort, age, measured};
use crate::snapshot::{ByteMetric, EntryKind};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Filters {
    pub field: Field,
    pub case: Case,
    pub pattern: bool,
    pub hidden: bool,
    pub kind: Option<EntryKind>,
    pub min_bytes: Option<u64>,
    pub max_bytes: Option<u64>,
    pub min_age: Option<Duration>,
    pub max_age: Option<Duration>,
    pub category: Option<String>,
    pub sort: Sort,
}

impl Filters {
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut filters = Self::default();
        let mut seen = std::collections::HashSet::new();
        for term in text.split_whitespace() {
            let (key, value) = term
                .split_once('=')
                .ok_or(Error::Invalid("filters use key=value, separated by spaces"))?;
            if !seen.insert(key) {
                return Err(Error::Invalid("a filter was supplied more than once"));
            }
            match key {
                "field" => {
                    filters.field = match value {
                        "either" => Field::Either,
                        "name" => Field::Name,
                        "path" => Field::Path,
                        _ => return Err(Error::Invalid("field must be either, name or path")),
                    }
                }
                "case" => {
                    filters.case = match value {
                        "platform" => Case::Platform,
                        "sensitive" => Case::Sensitive,
                        "insensitive" => Case::Insensitive,
                        _ => {
                            return Err(Error::Invalid(
                                "case must be platform, sensitive or insensitive",
                            ));
                        }
                    }
                }
                "pattern" => filters.pattern = boolean(value)?,
                "hidden" => filters.hidden = boolean(value)?,
                "type" => {
                    filters.kind = Some(match value {
                        "file" => EntryKind::File,
                        "directory" => EntryKind::Directory,
                        "symlink" => EntryKind::Symlink,
                        "other" => EntryKind::Other,
                        _ => {
                            return Err(Error::Invalid(
                                "type must be file, directory, symlink or other",
                            ));
                        }
                    })
                }
                "min-bytes" => filters.min_bytes = Some(number(value)?),
                "max-bytes" => filters.max_bytes = Some(number(value)?),
                "min-age" => filters.min_age = Some(duration(value)?),
                "max-age" => filters.max_age = Some(duration(value)?),
                "category" => filters.category = Some(value.to_owned()),
                "sort" => {
                    filters.sort = match value {
                        "match" => Sort::Match,
                        "path" => Sort::Path,
                        "size" => Sort::Size,
                        "newest" => Sort::Newest,
                        "oldest" => Sort::Oldest,
                        "type" => Sort::Type,
                        "category" => Sort::Category,
                        _ => {
                            return Err(Error::Invalid(
                                "sort must be match, path, size, newest, oldest, type or category",
                            ));
                        }
                    }
                }
                _ => return Err(Error::Invalid("unknown search filter")),
            }
        }
        filters.validate()?;
        Ok(filters)
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self
            .min_bytes
            .zip(self.max_bytes)
            .is_some_and(|(min, max)| min > max)
            || self
                .min_age
                .zip(self.max_age)
                .is_some_and(|(min, max)| min > max)
        {
            return Err(Error::Invalid("a minimum filter exceeds its maximum"));
        }
        if let Some(category) = self.category.as_deref()
            && !matches!(category, "large" | "temporary" | "cache" | "build")
        {
            return Err(Error::Invalid(
                "category must be large, temporary, cache or build",
            ));
        }
        Ok(())
    }

    pub(crate) fn includes(
        &self,
        hit: &Hit,
        metric: ByteMetric,
        reference: std::time::SystemTime,
    ) -> bool {
        within(
            measured(hit.sizes().get(metric)),
            self.min_bytes,
            self.max_bytes,
        ) && within(age(hit, reference), self.min_age, self.max_age)
    }
}

fn within<T: Ord + Copy>(value: Option<T>, min: Option<T>, max: Option<T>) -> bool {
    (min.is_none() || value.zip(min).is_some_and(|(value, min)| value >= min))
        && (max.is_none() || value.zip(max).is_some_and(|(value, max)| value <= max))
}

fn boolean(value: &str) -> Result<bool, Error> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(Error::Invalid("pattern and hidden take true or false")),
    }
}

fn number(value: &str) -> Result<u64, Error> {
    if value.is_empty() || !value.bytes().all(|digit| digit.is_ascii_digit()) {
        return Err(Error::Invalid("expected a nonnegative integer"));
    }
    value
        .parse()
        .map_err(|_| Error::Invalid("filter number is too large"))
}

fn duration(value: &str) -> Result<Duration, Error> {
    let split = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    let (count, unit) = value.split_at(split);
    let seconds = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(Error::Invalid("age units are s, m, h or d")),
    };
    number(count)?
        .checked_mul(seconds)
        .map(Duration::from_secs)
        .ok_or(Error::Invalid("age filter is too large"))
}

/// Resolve a scope lexically. Indexed paths stay usable after the live tree
/// disappears. Parent components are rejected to avoid traversing links.
pub fn absolute_scope(path: &Path) -> Result<std::path::PathBuf, Error> {
    let absolute = std::path::absolute(path).map_err(|error| Error::Source(Box::new(error)))?;
    if absolute
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(Error::Invalid(
            "indexed scope cannot contain parent components",
        ));
    }
    Ok(absolute.components().collect())
}
