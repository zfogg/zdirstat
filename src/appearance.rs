//! Terminal appearance policy shared by one-shot output and the interactive map.

use std::{
    env,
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
        self.theme.is_none()
            && self.color != ColorChoice::Never
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
            && supports_query(
                cfg!(windows),
                env::var("TERM").ok().as_deref(),
                env::var_os("WT_SESSION").is_some_and(|value| !value.is_empty()),
                env::var_os("TMUX").is_some_and(|value| !value.is_empty()),
            )
    }
}

// Gate before the library opens the controlling terminal or writes OSC/DA1. Only
// admit known families. In particular tmux and screen aliases can name an xterm.
fn supports_query(windows: bool, term: Option<&str>, wt: bool, tmux: bool) -> bool {
    if tmux || term == Some("dumb") {
        return false;
    }
    if windows {
        return wt;
    }
    term.is_some_and(|term| {
        ["xterm", "alacritty", "wezterm", "foot", "kitty"]
            .iter()
            .any(|family| {
                term == *family
                    || term
                        .strip_prefix(family)
                        .is_some_and(|s| s.starts_with('-'))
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

    #[derive(Debug)]
    pub(crate) enum Probe {
        Ready,
        Pending(Instant),
        // OSC replies have no request ID. Stop after a timeout so a late reply
        // cannot be mistaken for a reply to a later query.
        TimedOut,
    }

    pub(crate) struct QueryCache {
        state: Probe,
        last_start: Option<Instant>,
        pub(super) theme: Theme,
    }

    impl QueryCache {
        pub(crate) fn new() -> Self {
            Self {
                state: Probe::Ready,
                last_start: None,
                theme: Theme::Dark,
            }
        }

        pub(crate) fn due(&self, now: Instant) -> bool {
            matches!(self.state, Probe::Ready)
                && self
                    .last_start
                    .is_none_or(|last| now.duration_since(last) >= MIN_QUERY_INTERVAL)
        }

        pub(crate) fn started(&mut self, now: Instant) {
            self.last_start = Some(now);
            self.state = Probe::Pending(now + REPLY_TIMEOUT);
        }

        pub(crate) fn pending(&self) -> Option<Instant> {
            match self.state {
                Probe::Pending(deadline) => Some(deadline),
                _ => None,
            }
        }

        pub(crate) fn expire(&mut self, now: Instant) {
            if self.pending().is_some_and(|deadline| now >= deadline) {
                self.state = Probe::TimedOut;
            }
        }

        pub(crate) fn reply(
            &mut self,
            now: Instant,
            color: &terminal_colorsaurus::Color,
        ) -> Option<Theme> {
            self.expire(now);
            self.pending()?;
            self.state = Probe::Ready;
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
    fn known_unsupported_and_multiplexed_terminals_do_not_probe() {
        for term in [
            None,
            Some("dumb"),
            Some("linux"),
            Some("screen-256color"),
            Some("tmux-256color"),
        ] {
            assert!(!supports_query(false, term, false, false));
        }
        assert!(!supports_query(false, Some("xterm-256color"), false, true));
        assert!(supports_query(false, Some("xterm-256color"), false, false));
        assert!(supports_query(true, None, true, false));
        assert!(!supports_query(true, None, false, false));
        assert!(!supports_query(true, Some("dumb"), true, false));
    }

    #[cfg(unix)]
    #[test]
    fn cache_rate_limits_and_keeps_the_last_success_on_timeout() {
        use std::time::Instant;
        let mut cache = QueryCache::new();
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
