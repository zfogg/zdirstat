//! Human-readable presentation for measurements and timestamps.

use std::{
    borrow::Cow,
    fmt,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Local};

use crate::snapshot::Bytes;

/// Format a Windows extended-length path for display, not filesystem operations.
pub fn simplify_windows_verbatim_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
        && let std::path::Prefix::VerbatimUNC(server, share) = prefix.kind()
    {
        let mut unc = std::ffi::OsString::from(r"\\");
        unc.push(server);
        unc.push(r"\");
        unc.push(share);
        let mut normal = PathBuf::from(unc);
        normal.extend(path.components().skip(2).map(|part| part.as_os_str()));
        return Cow::Owned(normal);
    }
    Cow::Borrowed(dunce::simplified(path))
}

/// Abbreviate a path underneath the supplied home directory for display.
pub fn abbreviate_home_path(path: &Path, home: Option<&Path>) -> PathBuf {
    let path = simplify_windows_verbatim_path(path);
    let path = path.as_ref();
    if let Some(home) = home {
        let home = simplify_windows_verbatim_path(home);
        let home = home.as_ref();
        if let Some(relative) = relative_to_home(path, home) {
            return Path::new("~").join(relative);
        }
        if let Some(canonical) = canonical_display_home(home)
            && let Some(relative) = relative_to_home(path, canonical)
        {
            return Path::new("~").join(relative);
        }
    }
    path.to_path_buf()
}

fn relative_to_home<'a>(path: &'a Path, home: &Path) -> Option<&'a Path> {
    if let Ok(relative) = path.strip_prefix(home) {
        return Some(relative);
    }
    #[cfg(windows)]
    {
        let mut parts = path.components();
        if home.components().all(|expected| {
            parts.next().is_some_and(|actual| {
                actual.as_os_str().to_string_lossy().to_lowercase()
                    == expected.as_os_str().to_string_lossy().to_lowercase()
            })
        }) {
            return Some(parts.as_path());
        }
    }
    None
}

// Filesystem scans commonly return canonical paths even when HOME names a
// symlink. Resolve the process home once, rather than on each rendered path.
fn canonical_display_home(home: &Path) -> Option<&'static Path> {
    static HOME_ALIAS: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();
    let (configured, canonical) = HOME_ALIAS
        .get_or_init(|| {
            let configured = display_home()?;
            let canonical = std::fs::canonicalize(&configured).ok()?;
            let canonical = simplify_windows_verbatim_path(&canonical).into_owned();
            Some((configured, canonical))
        })
        .as_ref()?;
    (simplify_windows_verbatim_path(configured).as_ref() == home).then_some(canonical.as_path())
}

/// Resolve the user's home directory for presentation.
pub fn display_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
}

/// Ellipsis suitable for the selected terminal glyph set.
pub fn ellipsis(glyphs: crate::map::Glyphs) -> &'static str {
    match glyphs {
        crate::map::Glyphs::Utf8 => "…",
        crate::map::Glyphs::Ascii => "...",
    }
}

/// Select decimal (SI) or binary (IEC) byte units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteUnits {
    Si,
    Iec,
}

pub use crate::tui::colors::SizeColor;

pub fn size_color(value: Bytes) -> Option<SizeColor> {
    match value {
        Bytes::Known(value) | Bytes::Partial(value) => Some(size_band(value.into())),
        Bytes::Unknown => None,
    }
}

/// Return the formatted number and its uncolored suffix separately, along with its size band.
pub fn format_colored_bytes(value: u128, units: ByteUnits) -> (String, String, SizeColor) {
    let formatted = format_pretty_bytes(value, units);
    let (number, suffix) = formatted.split_once(' ').expect("byte format has a unit");
    (number.to_owned(), format!(" {suffix}"), size_band(value))
}

fn size_band(value: u128) -> SizeColor {
    if value <= 4 * 1024 * 1024 {
        SizeColor::Blue
    } else if value <= 256 * 1024 * 1024 {
        SizeColor::Green
    } else if value <= 2 * 1024 * 1024 * 1024 {
        SizeColor::Yellow
    } else {
        SizeColor::Red
    }
}

/// Format a byte count to one decimal place once it reaches the chosen unit threshold.
pub fn format_pretty_bytes(value: u128, units: ByteUnits) -> String {
    const SI: [&str; 11] = [
        "B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB", "RB", "QB",
    ];
    const IEC: [&str; 9] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB", "YiB"];
    let (base, suffixes): (u128, &[&str]) = match units {
        ByteUnits::Si => (1000, &SI),
        ByteUnits::Iec => (1024, &IEC),
    };
    let mut divisor = 1;
    let mut index = 0;
    while index + 1 < suffixes.len() && value / divisor >= base {
        divisor *= base;
        index += 1;
    }
    if index == 0 {
        return format!("{value} B");
    }
    let whole = value / divisor;
    let decimal = (value % divisor * 10 + divisor / 2) / divisor;
    if whole == base - 1 && decimal == 10 && index + 1 < suffixes.len() {
        return format!("1.0 {}", suffixes[index + 1]);
    }
    format!(
        "{}.{} {}",
        whole + decimal / 10,
        decimal % 10,
        suffixes[index]
    )
}

/// Preserve incomplete and unavailable measurements in human-readable output.
pub fn format_byte_measure(value: Bytes, units: ByteUnits) -> String {
    match value {
        Bytes::Known(value) => format_pretty_bytes(value.into(), units),
        Bytes::Partial(value) => format!("{} partial", format_pretty_bytes(value.into(), units)),
        Bytes::Unknown => "unavailable".into(),
    }
}

/// Format map labels while retaining their compact partial and unknown markers.
pub fn format_compact_byte_measure(value: Bytes, units: ByteUnits) -> String {
    match value {
        Bytes::Known(value) => format_pretty_bytes(value.into(), units),
        Bytes::Partial(value) => {
            let formatted = format_pretty_bytes(value.into(), units);
            let (number, unit) = formatted.rsplit_once(' ').unwrap();
            format!("{number}+ {unit}")
        }
        Bytes::Unknown => "unknown".into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTimestamp {
    pub date_time: String,
    pub relative_age: String,
}

impl fmt::Display for LocalTimestamp {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{} ({})", self.date_time, self.relative_age)
    }
}

/// Format the local time at the given instant and its age against the caller's clock.
pub fn format_local_timestamp(
    value: Option<SystemTime>,
    reference: SystemTime,
) -> Option<LocalTimestamp> {
    let value = value?;
    let nanos = match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    let utc = DateTime::from_timestamp(
        nanos.div_euclid(1_000_000_000).try_into().ok()?,
        nanos.rem_euclid(1_000_000_000) as u32,
    )?;
    let local = utc.with_timezone(&Local);
    let date_time = local
        .naive_utc()
        .checked_add_offset(*local.offset())?
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let (future, seconds) = match reference.duration_since(value) {
        Ok(age) => (false, age.as_secs()),
        Err(error) => (true, error.duration().as_secs()),
    };
    let relative_age = if seconds == 0 {
        "now".into()
    } else {
        let (scale, unit) = [
            (31_536_000, "year"),
            (604_800, "week"),
            (86_400, "day"),
            (3_600, "hour"),
            (60, "minute"),
            (1, "second"),
        ]
        .into_iter()
        .find(|(scale, _)| seconds >= *scale)?;
        let count = seconds / scale;
        let plural = if count == 1 { "" } else { "s" };
        if future {
            format!("in {count} {unit}{plural}")
        } else {
            format!("{count} {unit}{plural} ago")
        }
    };
    Some(LocalTimestamp {
        date_time,
        relative_age,
    })
}

/// Format a native path for display, keeping separators and escaping unsafe names.
pub fn display_path(path: &std::path::Path, glyphs: crate::map::Glyphs) -> String {
    let path = abbreviate_home_path(path, display_home().as_deref());
    let mut output = String::new();
    let mut after_name = false;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => {
                #[cfg(windows)]
                {
                    use std::path::Prefix;
                    let safe = |part| crate::map::escape_label(part, glyphs);
                    output = match prefix.kind() {
                        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                            format!("{}:", char::from(drive))
                        }
                        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                            format!(r"\\{}\{}", safe(server), safe(share))
                        }
                        Prefix::DeviceNS(device) => format!(r"\\.\{}", safe(device)),
                        Prefix::Verbatim(device) => format!(r"\\?\{}", safe(device)),
                    };
                }
                #[cfg(not(windows))]
                let _ = prefix;
            }
            std::path::Component::RootDir => {
                output.push(std::path::MAIN_SEPARATOR);
                after_name = false;
            }
            name => {
                if after_name {
                    output.push(std::path::MAIN_SEPARATOR);
                }
                output.push_str(&crate::map::escape_label(name.as_os_str(), glyphs));
                after_name = true;
            }
        }
    }
    output
}

/// Keep the end of a path visible without splitting graphemes or exceeding cells.
pub fn truncate_path_start(text: &str, columns: usize, glyphs: crate::map::Glyphs) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    if text.width() <= columns {
        return text.to_owned();
    }
    let marker = match glyphs {
        crate::map::Glyphs::Utf8 => "…",
        crate::map::Glyphs::Ascii => "...",
    };
    if columns < marker.width() {
        return marker.chars().take(columns).collect();
    }
    let mut used = 0;
    let mut start = text.len();
    for (offset, grapheme) in text.grapheme_indices(true).rev() {
        let width = grapheme.width();
        if used + width > columns - marker.width() {
            break;
        }
        used += width;
        start = offset;
    }
    let suffix = &text[start..];
    let suffix = suffix
        .find(['/', '\\'])
        .map(|i| &suffix[i..])
        .filter(|part| part.len() > 1)
        .unwrap_or(suffix);
    format!("{marker}{suffix}")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn home_abbreviation_respects_path_components() {
        let home = Path::new("/home/alex");
        assert_eq!(
            abbreviate_home_path(Path::new("/home/alex/.dotfiles"), Some(home)),
            Path::new("~").join(".dotfiles")
        );
        assert_eq!(
            abbreviate_home_path(Path::new("/home/alexander/file"), Some(home)),
            Path::new("/home/alexander/file")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_extended_paths_are_simplified_for_display() {
        assert_eq!(
            simplify_windows_verbatim_path(Path::new(r"\\?\C:\")).as_ref(),
            Path::new(r"C:\")
        );
        assert_eq!(
            simplify_windows_verbatim_path(Path::new(r"\\?\UNC\server\share\file")).as_ref(),
            Path::new(r"\\server\share\file")
        );
        let canonical_home =
            simplify_windows_verbatim_path(Path::new(r"\\?\UNC\server\share\home")).into_owned();
        let canonical_child =
            simplify_windows_verbatim_path(Path::new(r"\\?\UNC\server\share\home\child"))
                .into_owned();
        assert_eq!(
            relative_to_home(&canonical_child, &canonical_home),
            Some(Path::new("child"))
        );
    }

    #[test]
    fn byte_units_promote_at_the_chosen_threshold() {
        for (units, base, prefix, next) in [
            (ByteUnits::Si, 1000, "kB", "MB"),
            (ByteUnits::Iec, 1024, "KiB", "MiB"),
        ] {
            assert_eq!(
                format_pretty_bytes(base - 1, units),
                format!("{} B", base - 1)
            );
            assert_eq!(format_pretty_bytes(base, units), format!("1.0 {prefix}"));
            assert_eq!(
                format_pretty_bytes(base * base - base, units),
                format!("{}.0 {prefix}", base - 1)
            );
            assert_eq!(
                format_pretty_bytes(base * base - 1, units),
                format!("1.0 {next}")
            );
            assert_eq!(
                format_pretty_bytes(base * base, units),
                format!("1.0 {next}")
            );
            assert_eq!(
                format_byte_measure(Bytes::Partial(base as u64), units),
                format!("1.0 {prefix} partial")
            );
            assert_eq!(format_byte_measure(Bytes::Unknown, units), "unavailable");
        }
        assert_eq!(format_pretty_bytes(1 << 80, ByteUnits::Iec), "1.0 YiB");
        assert_eq!(format_pretty_bytes(10u128.pow(30), ByteUnits::Si), "1.0 QB");
        assert!(format_pretty_bytes(u128::MAX, ByteUnits::Iec).ends_with(" YiB"));
    }

    #[test]
    fn timestamp_uses_the_instant_and_the_callers_reference() {
        let reference = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for (delta, direction, age) in [
            (1, false, "1 second ago"),
            (18_000, false, "5 hours ago"),
            (7_200, true, "in 2 hours"),
            (0, false, "now"),
        ] {
            let delta = Duration::from_secs(delta);
            let value = if direction {
                reference + delta
            } else {
                reference - delta
            };
            let formatted = format_local_timestamp(Some(value), reference).unwrap();
            let expected = DateTime::<Local>::from(value)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            assert_eq!(formatted.date_time, expected);
            assert_eq!(formatted.relative_age, age);
            assert_eq!(formatted.to_string(), format!("{expected} ({age})"));
        }
        assert!(format_local_timestamp(None, reference).is_none());
    }
}

#[cfg(test)]
mod path_truncation_tests {
    use super::*;
    use crate::map::Glyphs;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn preserves_path_suffix_and_grapheme_boundaries() {
        for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
            let path = "root/very-long-directory/界界/file.rs";
            let clipped = truncate_path_start(path, 16, glyphs);
            assert!(clipped.ends_with("/file.rs"));
            assert!(clipped.width() <= 16);
            assert!(clipped.starts_with(if glyphs == Glyphs::Utf8 { "…" } else { "..." }));
        }
        assert_eq!(truncate_path_start("a/b", 3, Glyphs::Utf8), "a/b");
    }
}

#[cfg(test)]
mod size_color_tests {
    use super::*;

    #[test]
    fn thresholds_use_bytes_and_leave_units_separate() {
        for (value, expected) in [
            (0, SizeColor::Blue),
            (4 << 20, SizeColor::Blue),
            ((4 << 20) + 1, SizeColor::Green),
            (256 << 20, SizeColor::Green),
            ((256 << 20) + 1, SizeColor::Yellow),
            (2 << 30, SizeColor::Yellow),
            ((2 << 30) + 1, SizeColor::Red),
        ] {
            let (number, suffix, color) = format_colored_bytes(value, ByteUnits::Iec);
            assert_eq!(color, expected);
            assert_eq!(
                format!("{number}{suffix}"),
                format_pretty_bytes(value, ByteUnits::Iec)
            );
            assert!(suffix.starts_with(' '));
        }
    }
}
