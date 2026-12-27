//! Terminal text capabilities, resolved without sending terminal queries.

/// Whether the active terminal is expected to display UTF-8 glyphs.
/// Locale and console code page are encoding evidence; OSC has no standard
/// query for a terminal's Unicode support.
pub fn supports_utf8() -> bool {
    if std::env::var_os("WT_SESSION").is_some() {
        return true;
    }
    #[cfg(windows)]
    {
        let term = std::env::var("TERM").unwrap_or_default();
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        if windows_unicode_terminal(&term, &colorterm) {
            return true;
        }
        // SAFETY: This function takes no pointers and does not mutate console state.
        unsafe { windows_sys::Win32::System::Console::GetConsoleOutputCP() == 65001 }
    }
    #[cfg(not(windows))]
    {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.is_empty());
        locale.as_deref().is_some_and(locale_is_utf8)
    }
}

#[cfg(any(windows, test))]
fn windows_unicode_terminal(term: &str, colorterm: &str) -> bool {
    let term = term.to_ascii_lowercase();
    if term == "dumb" {
        return false;
    }
    term.starts_with("xterm")
        || term.starts_with("screen")
        || term.starts_with("tmux")
        || matches!(term.as_str(), "wezterm" | "kitty" | "alacritty" | "foot")
        || colorterm.eq_ignore_ascii_case("truecolor")
        || colorterm.eq_ignore_ascii_case("24bit")
}

#[cfg(any(not(windows), test))]
fn locale_is_utf8(locale: &str) -> bool {
    let normalized = locale.to_ascii_lowercase().replace(['-', '_'], "");
    normalized.contains("utf8")
}

/// Read an explicit icon style override from `ZDIRSTAT_ICONS` (`nerd` | `emoji` | `ascii`).
pub fn configured_icon_style_env() -> Option<crate::file_type::IconStyle> {
    std::env::var("ZDIRSTAT_ICONS")
        .ok()
        .as_deref()
        .and_then(parse_icon_style_env)
}

/// Whether the active terminal should default to Nerd Font v3 icons when rendering UTF-8.
///
/// Honors `ZDIRSTAT_ICONS` first. When `is_tty` is `true`, enables Nerd Font icons if
/// `EZA_ICONS_AUTO` or `NERD_FONT` is set to a truthy value, or if the terminal is known to
/// bundle Nerd Font Symbols natively (`WezTerm` or `ghostty`).
pub fn prefers_nerd_font(is_tty: bool) -> bool {
    let zdirstat_icons = std::env::var("ZDIRSTAT_ICONS").ok();
    let eza_icons_auto = std::env::var("EZA_ICONS_AUTO").ok();
    let nerd_font = std::env::var("NERD_FONT").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let term = std::env::var("TERM").ok();
    prefers_nerd_font_from(
        is_tty,
        zdirstat_icons.as_deref(),
        eza_icons_auto.as_deref(),
        nerd_font.as_deref(),
        term_program.as_deref(),
        term.as_deref(),
    )
}

fn parse_icon_style_env(value: &str) -> Option<crate::file_type::IconStyle> {
    use crate::file_type::IconStyle;
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("nerd") {
        Some(IconStyle::Nerd)
    } else if trimmed.eq_ignore_ascii_case("emoji") {
        Some(IconStyle::Emoji)
    } else if trimmed.eq_ignore_ascii_case("ascii") {
        Some(IconStyle::Ascii)
    } else {
        None
    }
}

fn env_flag_enabled(value: Option<&str>) -> bool {
    let Some(trimmed) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    !trimmed.eq_ignore_ascii_case("0")
        && !trimmed.eq_ignore_ascii_case("false")
        && !trimmed.eq_ignore_ascii_case("no")
        && !trimmed.eq_ignore_ascii_case("off")
        && !trimmed.eq_ignore_ascii_case("never")
}

fn prefers_nerd_font_from(
    is_tty: bool,
    zdirstat_icons: Option<&str>,
    eza_icons_auto: Option<&str>,
    nerd_font: Option<&str>,
    term_program: Option<&str>,
    term: Option<&str>,
) -> bool {
    if let Some(raw) = zdirstat_icons.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(style) = parse_icon_style_env(raw) {
            return style == crate::file_type::IconStyle::Nerd;
        }
        if raw.eq_ignore_ascii_case("never") {
            return false;
        }
    }
    if !is_tty {
        return false;
    }
    if env_flag_enabled(eza_icons_auto) || env_flag_enabled(nerd_font) {
        return true;
    }
    if let Some(program) = term_program.map(str::trim)
        && (program.eq_ignore_ascii_case("wezterm") || program.eq_ignore_ascii_case("ghostty"))
    {
        return true;
    }
    if let Some(term) = term.map(str::trim)
        && (term.eq_ignore_ascii_case("xterm-ghostty") || term.eq_ignore_ascii_case("wezterm"))
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::file_type::IconStyle;

    use super::{
        locale_is_utf8, parse_icon_style_env, prefers_nerd_font_from, windows_unicode_terminal,
    };

    #[test]
    fn recognizes_utf8_locale_spellings() {
        for value in ["en_US.UTF-8", "C.UTF8", "utf_8"] {
            assert!(locale_is_utf8(value));
        }
        for value in ["C", "POSIX", "en_US.ISO-8859-1", ""] {
            assert!(!locale_is_utf8(value));
        }
    }

    #[test]
    fn recognizes_unicode_terminal_hints_without_querying_input() {
        assert!(windows_unicode_terminal("xterm-direct", ""));
        assert!(windows_unicode_terminal("", "truecolor"));
        assert!(!windows_unicode_terminal("dumb", "truecolor"));
        assert!(!windows_unicode_terminal("vt100", ""));
    }

    #[test]
    fn parses_zdirstat_icons_env_case_insensitively() {
        assert_eq!(parse_icon_style_env("nerd"), Some(IconStyle::Nerd));
        assert_eq!(parse_icon_style_env(" NERD "), Some(IconStyle::Nerd));
        assert_eq!(parse_icon_style_env("Emoji"), Some(IconStyle::Emoji));
        assert_eq!(parse_icon_style_env("ASCII"), Some(IconStyle::Ascii));
        assert_eq!(parse_icon_style_env("auto"), None);
        assert_eq!(parse_icon_style_env(""), None);
    }

    #[test]
    fn detects_nerd_font_preference_from_env_and_bundled_terminals() {
        // Explicit ZDIRSTAT_ICONS overrides everything.
        assert!(prefers_nerd_font_from(
            false,
            Some("nerd"),
            None,
            None,
            None,
            None
        ));
        assert!(!prefers_nerd_font_from(
            true,
            Some("emoji"),
            Some("1"),
            Some("1"),
            Some("WezTerm"),
            Some("xterm-ghostty")
        ));
        assert!(!prefers_nerd_font_from(
            true,
            Some("ascii"),
            None,
            None,
            Some("ghostty"),
            None
        ));
        assert!(!prefers_nerd_font_from(
            true,
            Some("never"),
            None,
            None,
            Some("WezTerm"),
            None
        ));

        // Piped output without ZDIRSTAT_ICONS=nerd defaults to false even in WezTerm/Ghostty.
        assert!(!prefers_nerd_font_from(
            false,
            None,
            Some("1"),
            Some("1"),
            Some("WezTerm"),
            Some("xterm-ghostty")
        ));

        // Interactive TTY opt-in env vars.
        assert!(prefers_nerd_font_from(
            true,
            None,
            Some("1"),
            None,
            None,
            None
        ));
        assert!(prefers_nerd_font_from(
            true,
            None,
            Some("always"),
            None,
            None,
            None
        ));
        assert!(!prefers_nerd_font_from(
            true,
            None,
            Some("0"),
            None,
            None,
            None
        ));
        assert!(!prefers_nerd_font_from(
            true,
            None,
            Some("false"),
            None,
            None,
            None
        ));
        assert!(prefers_nerd_font_from(
            true,
            None,
            None,
            Some("true"),
            None,
            None
        ));
        assert!(!prefers_nerd_font_from(
            true,
            None,
            None,
            Some("off"),
            None,
            None
        ));

        // Terminals that bundle Nerd Font symbols natively.
        assert!(prefers_nerd_font_from(
            true,
            None,
            None,
            None,
            Some("WezTerm"),
            None
        ));
        assert!(prefers_nerd_font_from(
            true,
            None,
            None,
            None,
            Some("ghostty"),
            None
        ));
        assert!(prefers_nerd_font_from(
            true,
            None,
            None,
            None,
            None,
            Some("xterm-ghostty")
        ));
        assert!(prefers_nerd_font_from(
            true,
            None,
            None,
            None,
            None,
            Some("wezterm")
        ));

        // Generic TTY without bundled NF or opt-in defaults to false (zero tofu).
        assert!(!prefers_nerd_font_from(
            true,
            None,
            None,
            None,
            Some("Apple_Terminal"),
            Some("xterm-256color")
        ));
    }
}
