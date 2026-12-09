//! Terminal appearance policy shared by one-shot output and the interactive map.

use std::{
    env,
    ffi::OsStr,
    io::{self, IsTerminal},
    time::Duration,
};

use terminal_colorsaurus::{Color, QueryOptions};

use crate::palette::{ColorChoice, ColorDepth, TerminalPalette, Theme};

const REPLY_TIMEOUT: Duration = Duration::from_millis(120);

#[cfg(unix)]
const MIN_QUERY_INTERVAL: Duration = Duration::from_nanos(166_666_667);

#[derive(Clone, Copy, Debug, Default)]
pub struct Appearance {
    pub theme: Option<Theme>,
    pub color: ColorChoice,
}

impl Appearance {
    /// Style a destination using the explicit choice or the dark fallback.
    pub fn palette(self, stream: &impl IsTerminal) -> TerminalPalette {
        TerminalPalette {
            theme: self.theme.unwrap_or_default(),
            depth: ColorDepth::for_stream(self.color, stream),
        }
    }

    /// Resolve appearance for one-shot stdout. Call once, with no other input reader,
    /// and reuse the result for all styled output in this invocation.
    pub fn resolve_cli(self) -> Theme {
        self.resolve_with(self.eligible(), || {
            let mut options = QueryOptions::default();
            options.timeout = REPLY_TIMEOUT;
            terminal_colorsaurus::background_color(options).ok()
        })
    }

    fn resolve_with(self, eligible: bool, probe: impl FnOnce() -> Option<Color>) -> Theme {
        self.theme
            .or_else(|| eligible.then(probe).flatten().map(|color| classify(&color)))
            .unwrap_or_default()
    }

    pub(crate) fn eligible(self) -> bool {
        self.can_probe(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            env::var_os("NO_COLOR").as_deref(),
            env::var_os("TERM").as_deref(),
        )
    }

    fn can_probe(self, interactive: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
        self.theme.is_none()
            && self.color != ColorChoice::Never
            && interactive
            && no_color.is_none_or(OsStr::is_empty)
            && term != Some(OsStr::new("dumb"))
    }
}

// Positive identification can skip discovery. Generic terminfo names such as
// xterm-256color are aliases, and a multiplexer can change which replies arrive.
#[cfg(unix)]
pub(crate) fn known_osc_terminal() -> bool {
    let multiplexed = ["TMUX", "STY"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()));
    known_osc_identity(
        env::var("TERM_PROGRAM").ok().as_deref(),
        env::var("TERM").ok().as_deref(),
        env::var_os("WT_SESSION").is_some_and(|value| !value.is_empty()),
        env::var_os("XTERM_VERSION").is_some_and(|value| !value.is_empty()),
        multiplexed,
    )
}

#[cfg(unix)]
fn known_osc_identity(
    program: Option<&str>,
    term: Option<&str>,
    windows_terminal: bool,
    xterm_version: bool,
    multiplexed: bool,
) -> bool {
    if multiplexed
        || term.is_some_and(|term| term.starts_with("screen") || term.starts_with("tmux"))
    {
        return false;
    }

    // Terminal names and protocols verified by terminal-colorsaurus:
    // https://docs.rs/terminal-colorsaurus/1.0.3/terminal_colorsaurus/terminal_survey/
    const PROGRAMS: &[&str] = &[
        "alacritty",
        "apple_terminal",
        "contour",
        "ghostty",
        "hyper",
        "iterm.app",
        "kitty",
        "konsole",
        "rio",
        "vscode",
        "warpterminal",
        "wezterm",
        "zed",
    ];
    const TERMS: &[&str] = &[
        "alacritty",
        "contour",
        "foot",
        "ghostty",
        "kitty",
        "konsole",
        "mintty",
        "rio",
        "rxvt-unicode",
        "wezterm",
        "xterm-ghostty",
        "xterm-kitty",
        "zutty",
    ];
    windows_terminal
        || xterm_version
        || program.is_some_and(|name| {
            PROGRAMS
                .iter()
                .any(|known| name.eq_ignore_ascii_case(known))
        })
        || term.is_some_and(|name| {
            TERMS.iter().any(|known| {
                name == *known
                    || name
                        .strip_prefix(known)
                        .is_some_and(|suffix| suffix.starts_with('-'))
            })
        })
}

pub(crate) fn classify(color: &Color) -> Theme {
    if color.perceived_lightness() >= 0.5 {
        Theme::Light
    } else {
        Theme::Dark
    }
}

#[cfg(unix)]
pub(crate) use live::QueryCache;

#[cfg(unix)]
mod live {
    use std::time::Instant;

    use super::{MIN_QUERY_INTERVAL, REPLY_TIMEOUT, classify};
    use crate::palette::Theme;

    enum Probe {
        Untested,
        Ready,
        Pending { deadline: Instant, verified: bool },
        // Wait for a known terminal's stale reply before sending anything else.
        // An unverified terminal that misses the trial never gets a second query.
        TimedOut { verified: bool },
    }

    pub(crate) struct QueryCache {
        state: Probe,
        last_start: Option<Instant>,
        pub(super) theme: Theme,
    }

    impl QueryCache {
        pub(crate) fn new(known: bool) -> Self {
            Self {
                state: if known { Probe::Ready } else { Probe::Untested },
                last_start: None,
                theme: Theme::Dark,
            }
        }

        pub(crate) fn due(&self, now: Instant) -> bool {
            matches!(self.state, Probe::Ready | Probe::Untested)
                && self
                    .last_start
                    .is_none_or(|last| now.duration_since(last) >= MIN_QUERY_INTERVAL)
        }

        pub(crate) fn started(&mut self, now: Instant) {
            self.last_start = Some(now);
            self.state = Probe::Pending {
                deadline: now + REPLY_TIMEOUT,
                verified: matches!(self.state, Probe::Ready),
            };
        }

        pub(crate) fn pending(&self) -> Option<Instant> {
            match self.state {
                Probe::Pending { deadline, .. } => Some(deadline),
                _ => None,
            }
        }

        pub(crate) fn expire(&mut self, now: Instant) {
            if let Probe::Pending { deadline, verified } = self.state
                && now >= deadline
            {
                self.state = Probe::TimedOut { verified };
            }
        }

        pub(crate) fn reply(
            &mut self,
            now: Instant,
            color: &terminal_colorsaurus::Color,
        ) -> Option<Theme> {
            self.expire(now);
            match self.state {
                Probe::Pending { .. } => self.state = Probe::Ready,
                Probe::TimedOut { verified: true } => {
                    self.state = Probe::Ready;
                    return None;
                }
                _ => return None,
            }
            let theme = classify(color);
            (std::mem::replace(&mut self.theme, theme) != theme).then_some(theme)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_selects_explicit_theme_or_dark_without_touching_a_probe() {
        let unused = || panic!("must bypass the probe");
        for theme in [Theme::Light, Theme::Dark] {
            let explicit = Appearance {
                theme: Some(theme),
                ..Appearance::default()
            };
            assert_eq!(explicit.resolve_with(true, unused), theme);
        }
        let auto = Appearance::default();
        assert_eq!(auto.resolve_with(false, unused), Theme::Dark);
        assert_eq!(auto.resolve_with(true, || None), Theme::Dark);
        assert_eq!(
            auto.resolve_with(true, || Some(Color::rgb(65535, 65535, 65535))),
            Theme::Light
        );
        assert_eq!(
            auto.resolve_with(true, || Some(Color::rgb(0, 0, 0))),
            Theme::Dark
        );
    }

    #[test]
    fn terminal_names_do_not_predict_osc_support() {
        let auto = Appearance::default();
        for term in [
            None,
            Some("xterm-256color"),
            Some("tmux-256color"),
            Some("new-project"),
        ] {
            assert!(auto.can_probe(true, None, term.map(OsStr::new)));
        }
        assert!(!auto.can_probe(false, None, None));
        assert!(!auto.can_probe(true, Some(OsStr::new("1")), None));
        assert!(!auto.can_probe(true, None, Some(OsStr::new("dumb"))));
        let plain = Appearance {
            color: ColorChoice::Never,
            ..auto
        };
        assert!(!plain.can_probe(true, None, None));
        let explicit = Appearance {
            theme: Some(Theme::Light),
            ..auto
        };
        assert!(!explicit.can_probe(true, None, None));
    }

    #[cfg(unix)]
    #[test]
    fn whitelist_recognizes_specific_emulators_and_leaves_aliases_to_discovery() {
        assert!(known_osc_identity(
            Some("iTerm.app"),
            Some("xterm-256color"),
            false,
            false,
            false
        ));
        assert!(known_osc_identity(None, None, true, false, false));
        assert!(known_osc_identity(
            None,
            Some("foot-extra"),
            false,
            false,
            false
        ));
        assert!(!known_osc_identity(
            None,
            Some("xterm-256color"),
            false,
            false,
            false
        ));
        assert!(!known_osc_identity(
            Some("iTerm.app"),
            Some("tmux-256color"),
            false,
            false,
            false
        ));
        assert!(!known_osc_identity(
            Some("WezTerm"),
            Some("xterm-256color"),
            false,
            false,
            true
        ));
    }

    #[cfg(unix)]
    #[test]
    fn only_verified_sessions_can_resume_after_draining_a_late_reply() {
        use std::time::Instant;

        let start = Instant::now();
        let after_timeout = start + MIN_QUERY_INTERVAL;
        let white = Color::rgb(65535, 65535, 65535);
        for known in [false, true] {
            let mut cache = QueryCache::new(known);
            assert!(cache.due(start));
            cache.started(start);
            assert!(!cache.due(after_timeout));
            assert_eq!(cache.reply(after_timeout, &white), None);
            assert_eq!(cache.theme, Theme::Dark);
            assert_eq!(cache.due(after_timeout), known);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_rate_limits_and_keeps_the_last_success_on_timeout() {
        use std::time::Instant;
        let mut cache = QueryCache::new(false);
        let start = Instant::now();
        let white = Color::rgb(65535, 65535, 65535);
        assert!(cache.due(start));
        cache.started(start);
        assert_eq!(cache.pending(), Some(start + REPLY_TIMEOUT));
        for ms in 0..100 {
            assert!(!cache.due(start + Duration::from_millis(ms)));
        }
        assert_eq!(
            cache.reply(start + Duration::from_millis(100), &white),
            Some(Theme::Light)
        );
        assert!(!cache.due(start + MIN_QUERY_INTERVAL - Duration::from_nanos(1)));
        let next = start + MIN_QUERY_INTERVAL;
        assert!(cache.due(next));
        cache.started(next);
        assert_eq!(cache.reply(next + Duration::from_millis(25), &white), None);
        let last = next + MIN_QUERY_INTERVAL;
        assert!(cache.due(last));
        cache.started(last);
        cache.expire(last + REPLY_TIMEOUT);
        assert_eq!(cache.theme, Theme::Light);
        assert!(!cache.due(last + Duration::from_secs(1)));
        assert_eq!(
            cache.reply(last + Duration::from_secs(1), &Color::rgb(0, 0, 0)),
            None
        );
    }
}
