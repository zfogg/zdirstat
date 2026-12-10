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

#[cfg(test)]
mod tests {
    use super::{locale_is_utf8, windows_unicode_terminal};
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
}
