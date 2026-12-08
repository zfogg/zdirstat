//! Shared map colors and output adapters. Glyphs, labels and geometry belong to renderers.

use std::{env, ffi::OsStr, io::IsTerminal};

use anstream::{AutoStream, stream::RawStream};
use anstyle::{Ansi256Color, AnsiColor, Effects, RgbColor};
use clap_builder::builder::Styles;
use ratatui_core::style::{Color, Modifier, Style};

use crate::map::StyleRole;

pub use anstream::ColorChoice;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngStyle {
    pub ink: [u8; 3],
    pub fill: [u8; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    Monochrome,
    Ansi16,
    Ansi256,
    TrueColor,
}

impl ColorDepth {
    /// Resolve color from the destination and its advertised capabilities without terminal I/O.
    /// Plain files should always use Monochrome, independent of terminal color options.
    pub fn resolve(
        choice: ColorChoice,
        is_terminal: bool,
        term: Option<&OsStr>,
        colorterm: Option<&OsStr>,
        no_color: Option<&OsStr>,
    ) -> Self {
        let dumb = term == Some(OsStr::new("dumb"));
        match choice {
            ColorChoice::Never => return Self::Monochrome,
            ColorChoice::Auto
                if !is_terminal || dumb || no_color.is_some_and(|value| !value.is_empty()) =>
            {
                return Self::Monochrome;
            }
            _ => {}
        }
        // Forced color on redirects has no terminal whose capabilities we can assume.
        if !is_terminal || dumb {
            return Self::Ansi16;
        }
        let colorterm = colorterm.and_then(OsStr::to_str).unwrap_or_default();
        let term = term.and_then(OsStr::to_str).unwrap_or_default();
        if colorterm.eq_ignore_ascii_case("truecolor")
            || colorterm.eq_ignore_ascii_case("24bit")
            || term.ends_with("-direct")
        {
            Self::TrueColor
        } else if term.ends_with("-256color") {
            Self::Ansi256
        } else {
            Self::Ansi16
        }
    }

    /// Query process environment only. Use the destination stream, including stderr for errors.
    pub fn for_stream(choice: ColorChoice, stream: &impl IsTerminal) -> Self {
        Self::resolve(
            choice,
            stream.is_terminal(),
            env::var_os("TERM").as_deref(),
            env::var_os("COLORTERM").as_deref(),
            env::var_os("NO_COLOR").as_deref(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPalette {
    pub theme: Theme,
    pub depth: ColorDepth,
}

impl TerminalPalette {
    /// Apply the already-resolved policy to an ANSI text stream. Native Windows fallback is
    /// handled by anstream. Callers still need to escape control characters in path labels.
    pub fn stream<S: RawStream>(self, stream: S, choice: ColorChoice) -> AutoStream<S> {
        let effective = match (self.depth, choice) {
            (ColorDepth::Monochrome, _) | (_, ColorChoice::Never) => ColorChoice::Never,
            (_, ColorChoice::AlwaysAnsi) => ColorChoice::AlwaysAnsi,
            _ => ColorChoice::Always,
        };
        AutoStream::new(stream, effective)
    }

    pub fn anstyle(self, role: StyleRole) -> anstyle::Style {
        if self.depth == ColorDepth::Monochrome {
            return anstyle::Style::new();
        }
        let pair = self.theme.pair(role);
        let style = anstyle::Style::new()
            .fg_color(Some(pair.ink.anstyle(self.depth)))
            .bg_color(Some(pair.fill.anstyle(self.depth)));
        match role {
            StyleRole::Selection => style.effects(Effects::BOLD | Effects::UNDERLINE),
            StyleRole::Focus | StyleRole::Success | StyleRole::Warning | StyleRole::Error => {
                style.bold()
            }
            _ => style,
        }
    }

    pub fn ratatui(self, role: StyleRole) -> Style {
        let mut style = Style::new();
        if self.depth == ColorDepth::Monochrome {
            // Reset inherited colors in reused cells as well as on a fresh buffer.
            style = style.fg(Color::Reset).bg(Color::Reset);
        } else {
            let pair = self.theme.pair(role);
            style = style
                .fg(pair.ink.ratatui(self.depth))
                .bg(pair.fill.ratatui(self.depth));
        }
        match role {
            StyleRole::Selection => style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            StyleRole::Focus | StyleRole::Success | StyleRole::Warning | StyleRole::Error => {
                style.add_modifier(Modifier::BOLD)
            }
            _ => style,
        }
    }

    pub fn clap_styles(self) -> Styles {
        Styles::plain()
            .header(self.anstyle(StyleRole::Focus))
            .usage(self.anstyle(StyleRole::Focus))
            .literal(self.anstyle(StyleRole::Text))
            .placeholder(self.anstyle(StyleRole::Muted))
            .error(self.anstyle(StyleRole::Error))
            .valid(self.anstyle(StyleRole::Success))
            .invalid(self.anstyle(StyleRole::Warning))
            .context(self.anstyle(StyleRole::Muted))
            .context_value(self.anstyle(StyleRole::Text))
    }
}

impl Theme {
    /// The RGB token identified by the role. On surface roles this is the fill.
    pub fn rgb(self, role: StyleRole) -> [u8; 3] {
        self.token(role).rgb
    }

    /// Resolve the actual label ink and fill for raster consumers.
    pub fn png_style(self, role: StyleRole) -> PngStyle {
        let pair = self.pair(role);
        PngStyle {
            ink: pair.ink.rgb,
            fill: pair.fill.rgb,
        }
    }

    fn pair(self, role: StyleRole) -> Pair {
        let token = self.token(role);
        match role {
            StyleRole::Canvas | StyleRole::Panel | StyleRole::Selection => Pair {
                ink: self.token(StyleRole::Text),
                fill: token,
            },
            StyleRole::SiblingGroup(_) => Pair {
                ink: self.group_ink(token),
                fill: token,
            },
            _ => Pair {
                ink: token,
                fill: self.token(StyleRole::Canvas),
            },
        }
    }

    fn group_ink(self, fill: Token) -> Token {
        // Dark group swatches carry dark labels. The light theme uses deeper fills and
        // white labels, except in ANSI16 where both themes use the same five safe pairs.
        let ink = match self {
            Self::Dark => token(0x0e1721, 232, AnsiColor::Black),
            Self::Light => token(0xffffff, 231, AnsiColor::Black),
        };
        Token {
            ansi16: match fill.ansi16 {
                AnsiColor::Blue => AnsiColor::BrightWhite,
                _ => AnsiColor::Black,
            },
            ..ink
        }
    }

    fn token(self, role: StyleRole) -> Token {
        use AnsiColor as A;
        use StyleRole as R;

        match self {
            Self::Dark => match role {
                R::Canvas => token(0x0d1420, 233, A::Black),
                R::Panel => token(0x182335, 235, A::Black),
                R::Text => token(0xedf3ff, 255, A::BrightWhite),
                R::Muted => token(0xa7b9d3, 250, A::White),
                R::Rule => token(0x415474, 60, A::BrightBlack),
                R::Focus => token(0x59f2df, 86, A::BrightCyan),
                R::Success => token(0xbef582, 156, A::BrightGreen),
                R::Warning => token(0xffda82, 222, A::BrightYellow),
                R::Error => token(0xffabab, 217, A::BrightRed),
                R::Selection => token(0x213b50, 24, A::Black),
                R::SiblingGroup(id) => DARK_GROUPS[(id.0 % 5) as usize],
            },
            Self::Light => match role {
                R::Canvas => token(0xf7f9fd, 231, A::BrightWhite),
                R::Panel => token(0xe7eef8, 255, A::BrightWhite),
                R::Text => token(0x13243d, 235, A::Black),
                R::Muted => token(0x475c79, 60, A::Blue),
                R::Rule => token(0x8097b8, 103, A::BrightBlack),
                R::Focus => token(0x00695d, 23, A::Blue),
                R::Success => token(0x425f0c, 58, A::Black),
                R::Warning => token(0x7f4805, 130, A::Magenta),
                R::Error => token(0x9a252c, 88, A::Red),
                R::Selection => token(0xd5e9f3, 189, A::BrightWhite),
                R::SiblingGroup(id) => LIGHT_GROUPS[(id.0 % 5) as usize],
            },
        }
    }
}

use AnsiColor as A;

const DARK_GROUPS: [Token; 5] = [
    token(0x63cdc1, 79, A::BrightCyan),
    token(0x84b6f0, 111, A::Blue),
    token(0xbaa0f1, 147, A::BrightMagenta),
    token(0xc9df78, 186, A::BrightGreen),
    token(0xeec08a, 180, A::White),
];

const LIGHT_GROUPS: [Token; 5] = [
    token(0x1c6d65, 23, A::BrightCyan),
    token(0x365e90, 25, A::Blue),
    token(0x684d91, 60, A::BrightMagenta),
    token(0x52661b, 58, A::BrightGreen),
    token(0x80542d, 94, A::White),
];

#[derive(Clone, Copy)]
struct Pair {
    ink: Token,
    fill: Token,
}

#[derive(Clone, Copy)]
struct Token {
    rgb: [u8; 3],
    ansi256: u8,
    ansi16: AnsiColor,
}

const fn token(rgb: u32, ansi256: u8, ansi16: AnsiColor) -> Token {
    let [_, r, g, b] = rgb.to_be_bytes();
    Token {
        rgb: [r, g, b],
        ansi256,
        ansi16,
    }
}

impl Token {
    fn anstyle(self, depth: ColorDepth) -> anstyle::Color {
        let [r, g, b] = self.rgb;
        match depth {
            ColorDepth::TrueColor => RgbColor(r, g, b).into(),
            ColorDepth::Ansi256 => Ansi256Color(self.ansi256).into(),
            ColorDepth::Ansi16 => self.ansi16.into(),
            ColorDepth::Monochrome => unreachable!("monochrome emits no ANSI styles"),
        }
    }

    fn ratatui(self, depth: ColorDepth) -> Color {
        let [r, g, b] = self.rgb;
        match depth {
            ColorDepth::TrueColor => Color::Rgb(r, g, b),
            ColorDepth::Ansi256 => Color::Indexed(self.ansi256),
            ColorDepth::Ansi16 => match self.ansi16 {
                A::Black => Color::Black,
                A::Red => Color::Red,
                A::Green => Color::Green,
                A::Yellow => Color::Yellow,
                A::Blue => Color::Blue,
                A::Magenta => Color::Magenta,
                A::Cyan => Color::Cyan,
                A::White => Color::Gray,
                A::BrightBlack => Color::DarkGray,
                A::BrightRed => Color::LightRed,
                A::BrightGreen => Color::LightGreen,
                A::BrightYellow => Color::LightYellow,
                A::BrightBlue => Color::LightBlue,
                A::BrightMagenta => Color::LightMagenta,
                A::BrightCyan => Color::LightCyan,
                A::BrightWhite => Color::White,
            },
            ColorDepth::Monochrome => Color::Reset,
        }
    }
}
