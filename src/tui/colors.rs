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

/// Data-size bands are independent of the semantic status colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeColor {
    Blue,
    Green,
    Yellow,
    Red,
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
        let advertised = env::var_os("COLORTERM")
            .filter(|value| !value.is_empty())
            .or_else(|| env::var_os("WT_SESSION").map(|_| "truecolor".into()));
        Self::resolve(
            choice,
            stream.is_terminal(),
            env::var_os("TERM").as_deref(),
            advertised.as_deref(),
            env::var_os("NO_COLOR").as_deref(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPalette {
    pub theme: Theme,
    pub depth: ColorDepth,
}

/// Fallback styles for frame sources that do not provide a palette.
#[derive(Clone, Copy)]
pub(super) struct Colors {
    pub base: Style,
    pub panel: Style,
    pub focus: Style,
    pub theme: super::Theme,
}

impl Colors {
    pub fn new(theme: super::Theme) -> Self {
        let palette = fallback_palette(theme);
        let base = palette.ratatui(StyleRole::Canvas);
        Self {
            base,
            panel: palette.ratatui(StyleRole::Panel),
            focus: base.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            theme,
        }
    }

    pub fn tile(self, role: StyleRole) -> Style {
        fallback_palette(self.theme).ratatui(role)
    }
}

pub(super) fn fallback_palette(theme: super::Theme) -> TerminalPalette {
    match theme {
        super::Theme::Dark => TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        },
        super::Theme::Light => TerminalPalette {
            theme: Theme::Light,
            depth: ColorDepth::TrueColor,
        },
        super::Theme::Monochrome => TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        },
    }
}

pub(super) fn help_accent(theme: super::Theme) -> Color {
    match theme {
        super::Theme::Dark => Color::Rgb(89, 242, 223),
        super::Theme::Light => Color::Rgb(0, 105, 93),
        super::Theme::Monochrome => Color::Reset,
    }
}

pub(super) fn detail_key_style(style: Style, theme: super::Theme) -> Style {
    match theme {
        super::Theme::Dark => style.bg(Color::Rgb(91, 58, 132)),
        super::Theme::Light => style.bg(Color::Rgb(220, 202, 242)),
        super::Theme::Monochrome => style,
    }
    .add_modifier(Modifier::BOLD)
}

pub(super) fn light_review_choice(background: Color) -> Color {
    match background {
        Color::Rgb(..) => Color::Rgb(140, 42, 25),
        Color::Indexed(_) => Color::Indexed(88),
        _ => Color::Red,
    }
}

pub(super) fn light_review_accent(background: Color) -> Color {
    match background {
        Color::Rgb(..) => Color::Rgb(0, 82, 100),
        Color::Indexed(_) => Color::Indexed(24),
        _ => Color::Blue,
    }
}

impl TerminalPalette {
    /// Key labels stand out without changing the surrounding panel background.
    pub fn shortcut_ratatui(self) -> Style {
        let ink = if self.depth == ColorDepth::Monochrome {
            Color::Reset
        } else {
            match self.theme {
                Theme::Dark => token(0x59f2df, 86, AnsiColor::BrightCyan),
                Theme::Light => token(0x00695d, 23, AnsiColor::Blue),
            }
            .ratatui(self.depth)
        };
        Style::new().fg(ink).add_modifier(Modifier::BOLD)
    }

    /// Size numbers use an inverse surface, with inks chosen for that surface.
    pub fn size_anstyle(self, color: SizeColor) -> anstyle::Style {
        if self.depth == ColorDepth::Monochrome {
            return anstyle::Style::new();
        }
        let pair = self.theme.size_pair(color);
        anstyle::Style::new()
            .fg_color(Some(pair.ink.anstyle(self.depth)))
            .bg_color(Some(pair.fill.anstyle(self.depth)))
    }

    pub fn size_ratatui(self, color: SizeColor) -> Style {
        if self.depth == ColorDepth::Monochrome {
            return Style::new().fg(Color::Reset).bg(Color::Reset);
        }
        let pair = self.theme.size_pair(color);
        Style::new()
            .fg(pair.ink.ratatui(self.depth))
            .bg(pair.fill.ratatui(self.depth))
    }

    /// Foreground-only semantic icon color (no background, no bold/underline).
    pub fn icon_anstyle(self, color: crate::file_type::IconColor) -> anstyle::Style {
        if self.depth == ColorDepth::Monochrome {
            return anstyle::Style::new();
        }
        let Some(token) = self.theme.icon_token(color) else {
            return anstyle::Style::new();
        };
        anstyle::Style::new().fg_color(Some(token.anstyle(self.depth)))
    }

    /// Foreground-only semantic icon color for Ratatui widgets (preserves row background).
    pub fn icon_ratatui(self, color: crate::file_type::IconColor) -> Style {
        if self.depth == ColorDepth::Monochrome {
            return Style::new();
        }
        let Some(token) = self.theme.icon_token(color) else {
            return Style::new();
        };
        Style::new().fg(token.ratatui(self.depth))
    }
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
    fn icon_token(self, color: crate::file_type::IconColor) -> Option<Token> {
        use crate::file_type::IconColor as I;
        use AnsiColor as A;

        let tok = match (self, color) {
            (_, I::Default) => return None,
            (Self::Dark, I::Blue) => token(0x79b8ff, 111, A::BrightBlue),
            (Self::Dark, I::Cyan) => token(0x56d4dd, 80, A::BrightCyan),
            (Self::Dark, I::Green) => token(0x85e89d, 114, A::BrightGreen),
            (Self::Dark, I::Yellow) => token(0xffea7f, 222, A::BrightYellow),
            (Self::Dark, I::Orange) => token(0xffab70, 215, A::Yellow),
            (Self::Dark, I::Red) => token(0xf97583, 210, A::BrightRed),
            (Self::Dark, I::Magenta) => token(0xe69cf7, 177, A::BrightMagenta),
            (Self::Dark, I::Purple) => token(0xb392f0, 141, A::Magenta),
            (Self::Dark, I::Gray) => token(0x959da5, 247, A::White),
            (Self::Light, I::Blue) => token(0x0950b0, 25, A::Blue),
            (Self::Light, I::Cyan) => token(0x0b6b78, 24, A::Cyan),
            (Self::Light, I::Green) => token(0x17692c, 22, A::Green),
            (Self::Light, I::Yellow) => token(0x7a5200, 58, A::Yellow),
            (Self::Light, I::Orange) => token(0x9a3e00, 94, A::Red),
            (Self::Light, I::Red) => token(0xb01e2b, 124, A::Red),
            (Self::Light, I::Magenta) => token(0x8a247c, 90, A::Magenta),
            (Self::Light, I::Purple) => token(0x5a32a3, 55, A::Magenta),
            (Self::Light, I::Gray) => token(0x4f5b6b, 240, A::BrightBlack),
        };
        Some(tok)
    }

    fn size_pair(self, color: SizeColor) -> Pair {
        use AnsiColor as A;
        let (ink, fill) = match self {
            Self::Dark => (
                match color {
                    SizeColor::Blue => token(0x28558b, 25, A::Blue),
                    SizeColor::Green => token(0x35611f, 28, A::Green),
                    SizeColor::Yellow => token(0x805000, 94, A::Yellow),
                    SizeColor::Red => token(0xa32d38, 124, A::Red),
                },
                token(0xffffff, 231, A::BrightWhite),
            ),
            Self::Light => (
                match color {
                    SizeColor::Blue => token(0xa8c8f2, 153, A::BrightBlue),
                    SizeColor::Green => token(0xb5eaa2, 157, A::BrightGreen),
                    SizeColor::Yellow => token(0xffd381, 222, A::BrightYellow),
                    SizeColor::Red => token(0xffafb7, 217, A::BrightRed),
                },
                token(0x000000, 16, A::Black),
            ),
        };
        Pair { ink, fill }
    }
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
        // Each pastel family is paired with legible text for its theme.
        let ink = match self {
            Self::Dark => token(0x16212b, 234, AnsiColor::Black),
            Self::Light => token(0xf7f9fd, 231, AnsiColor::BrightWhite),
        };
        Token {
            ansi16: match self {
                Self::Light => match fill.ansi16 {
                    AnsiColor::Green | AnsiColor::Cyan => AnsiColor::Black,
                    _ => AnsiColor::BrightWhite,
                },
                Self::Dark => match fill.ansi16 {
                    AnsiColor::Blue => AnsiColor::BrightWhite,
                    _ => AnsiColor::Black,
                },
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
                R::Panel => token(0x212a36, 235, A::Black),
                R::Text => token(0xedf3ff, 255, A::BrightWhite),
                R::Muted => token(0xa7b9d3, 250, A::White),
                R::Rule => token(0x415474, 60, A::BrightBlack),
                R::Focus => token(0xc3daca, 151, A::BrightWhite),
                R::Success => token(0xbef582, 156, A::BrightGreen),
                R::Warning => token(0xffda82, 222, A::BrightYellow),
                R::Error => token(0xffabab, 217, A::BrightRed),
                R::Selection => token(0x213b50, 24, A::Black),
                R::SiblingGroup(id) => DARK_GROUPS[palette_index(id.0)],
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
                R::SiblingGroup(id) => LIGHT_GROUPS[palette_index(id.0)],
            },
        }
    }
}

use AnsiColor as A;

// A stable permutation gives nearby IDs varied hues without flicker on redraw.
fn palette_index(id: u64) -> usize {
    (id.wrapping_mul(5).wrapping_add(3) % 8) as usize
}

const DARK_GROUPS: [Token; 8] = [
    token(0xc9e7d3, 194, A::BrightCyan),
    token(0xc9d9f0, 153, A::Blue),
    token(0xded2e9, 189, A::BrightMagenta),
    token(0xe7e2ba, 187, A::BrightGreen),
    token(0xf0d4be, 223, A::BrightRed),
    token(0xedcbd2, 218, A::White),
    token(0xbde0df, 152, A::BrightCyan),
    token(0xf1dfbb, 229, A::BrightRed),
];

const LIGHT_GROUPS: [Token; 8] = [
    token(0x476d5c, 23, A::Green),
    token(0x4c6280, 60, A::Blue),
    token(0x6d587c, 60, A::Blue),
    token(0x626630, 58, A::Black),
    token(0x80603e, 94, A::Blue),
    token(0x7e5161, 95, A::Red),
    token(0x3c6a6c, 23, A::Cyan),
    token(0x796340, 94, A::Cyan),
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
