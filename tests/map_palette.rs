#[path = "support/map.rs"]
mod map;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::{collections::HashSet, ffi::OsStr, io::Write, path::Path};

use anstyle::{AnsiColor, Color as Ansi, RgbColor};
use ratatui_core::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use zdirstat::{
    map::{AgeBand, StyleRole, TileId},
    palette::{ColorChoice, ColorDepth, TerminalPalette, Theme},
    snapshot::EntryId,
};

use ColorDepth::{Ansi16, Ansi256, Monochrome, TrueColor};
use StyleRole::{
    Canvas, Error, Focus, Muted, Panel, Selection, SiblingGroup, Success, Text, Warning,
};

#[test]
fn terminal_policy_is_destination_specific_and_does_not_probe_appearance() {
    let depth =
        |choice, tty, term: Option<&str>, colorterm: Option<&str>, no_color: Option<&str>| {
            ColorDepth::resolve(
                choice,
                tty,
                term.map(OsStr::new),
                colorterm.map(OsStr::new),
                no_color.map(OsStr::new),
            )
        };
    let auto = ColorChoice::Auto;
    let tmux = Some("tmux-256color");
    let truecolor = Some("truecolor");
    assert_eq!(depth(auto, true, tmux, truecolor, None), TrueColor);
    assert_eq!(
        depth(auto, true, Some("xterm-direct"), None, None),
        TrueColor
    );
    assert_eq!(depth(auto, true, tmux, None, None), Ansi256);
    assert_eq!(depth(auto, true, Some("vt100"), None, None), Ansi16);
    assert_eq!(depth(auto, true, None, None, None), Ansi16);
    assert_eq!(depth(auto, true, tmux, truecolor, Some("0")), Monochrome);
    assert_eq!(depth(auto, true, tmux, truecolor, Some("")), TrueColor);
    assert_eq!(depth(auto, false, tmux, truecolor, None), Monochrome);
    assert_eq!(depth(auto, true, Some("dumb"), truecolor, None), Monochrome);
    assert_eq!(
        depth(ColorChoice::Never, true, tmux, truecolor, None),
        Monochrome
    );
    assert_eq!(
        depth(ColorChoice::Always, false, tmux, truecolor, Some("1")),
        Ansi16
    );
    assert_eq!(
        depth(ColorChoice::AlwaysAnsi, true, tmux, truecolor, Some("1")),
        TrueColor
    );
    assert_eq!(Theme::default(), Theme::Dark);
    assert_eq!(Theme::Light.rgb(Canvas), [0xf7, 0xf9, 0xfd]);
    assert_eq!(Theme::Dark.rgb(Canvas), [0x0d, 0x14, 0x20]);
}

#[test]
fn adapters_preserve_readable_label_pairs_at_each_color_depth() {
    let roles = [
        Canvas, Panel, Text, Muted, Focus, Success, Warning, Error, Selection,
    ]
    .into_iter()
    .chain((0..5).map(|group| SiblingGroup(EntryId(group))));
    for theme in [Theme::Dark, Theme::Light] {
        for depth in [TrueColor, Ansi256, Ansi16] {
            let palette = TerminalPalette { theme, depth };
            let mut sibling_fills = HashSet::new();
            for role in roles.clone() {
                let ansi = palette.anstyle(role);
                let style = palette.ratatui(role);
                let ink = actual_rgb(ansi.get_fg_color().unwrap());
                let fill = actual_rgb(ansi.get_bg_color().unwrap());
                let ratio = contrast(ink, fill);
                assert!(ratio >= 4.5, "{theme:?} {depth:?} {role:?} {ratio:.2}:1");
                assert_eq!(ratatui_rgb(style.fg.unwrap()), ink);
                assert_eq!(ratatui_rgb(style.bg.unwrap()), fill);
                if depth == TrueColor {
                    let png = theme.png_style(role);
                    assert_eq!((png.ink, png.fill), (ink, fill));
                }
                if let SiblingGroup(_) = role {
                    assert!(sibling_fills.insert(fill));
                    assert_ne!(
                        fill,
                        actual_rgb(palette.anstyle(Warning).get_fg_color().unwrap())
                    );
                }
            }
        }
    }
}

#[test]
fn fixture_cells_preserve_labels_and_non_color_states_at_both_widths() {
    for width in [40, 80] {
        let plain = fixture_cells(
            TerminalPalette {
                theme: Theme::Dark,
                depth: Monochrome,
            },
            width,
        );
        for theme in [Theme::Dark, Theme::Light] {
            for depth in [TrueColor, Ansi256, Ansi16, Monochrome] {
                let palette = TerminalPalette { theme, depth };
                let buffer = fixture_cells(palette, width);
                assert_eq!(symbols(&buffer), symbols(&plain));
                let selected = &buffer[(1, 1)];
                assert_eq!(selected.symbol(), ">");
                assert!(
                    selected
                        .modifier
                        .contains(Modifier::UNDERLINED | Modifier::BOLD)
                );
                assert_eq!(buffer[(0, 13)].symbol(), "!");
                assert_eq!(buffer[(0, 0)].symbol(), "|");
                assert_eq!(buffer[(1, 2)].symbol(), ".");
                assert_eq!(buffer[(1, 12)].symbol(), "#");
                assert_eq!(buffer[(width * 48 / 80 + 1, 2)].symbol(), ":");
                let archive_fill = buffer[(width * 48 / 80 + 1, 2)].bg;
                let docs_fill = buffer[(1, 2)].bg;
                if depth == Monochrome {
                    assert!(
                        buffer
                            .content()
                            .iter()
                            .all(|cell| { cell.fg == Color::Reset && cell.bg == Color::Reset })
                    );
                } else {
                    assert_ne!(archive_fill, docs_fill);
                    assert_eq!(buffer[(1, 12)].bg, docs_fill);
                    assert_ne!(selected.bg, docs_fill);
                }
            }
        }
    }
}

#[test]
fn redirected_and_disabled_text_emit_no_ansi_and_keep_content() {
    let theme = Theme::Dark;
    let colored = TerminalPalette {
        theme,
        depth: TrueColor,
    };
    let style = colored.anstyle(Warning);
    let line = format!("{style}! partial snapshot{style:#}\n");
    let forced = ColorChoice::AlwaysAnsi;
    let mut ansi = colored.stream(Vec::new(), forced);
    ansi.write_all(line.as_bytes()).unwrap();
    assert_eq!(ansi.into_inner(), line.as_bytes());
    assert!(line.contains("\x1b[38;2;"));
    assert_eq!(colored.clap_styles().get_error(), &colored.anstyle(Error));
    for choice in [ColorChoice::Auto, ColorChoice::Never] {
        let plain = TerminalPalette {
            theme,
            depth: ColorDepth::resolve(choice, false, None, None, None),
        };
        let mut stream = plain.stream(Vec::new(), choice);
        stream.write_all(line.as_bytes()).unwrap();
        assert_eq!(stream.into_inner(), b"! partial snapshot\n");
        assert_eq!(plain.clap_styles().get_header(), &anstyle::Style::new());
    }
}

// A consumer test double paints the hand-assigned fixture geometry into real Ratatui
// cells. The terminal text and TUI lanes own their production outlines, glyphs and labels.
fn fixture_cells(palette: TerminalPalette, width: u16) -> Buffer {
    let seed = snapshot::snapshot(Path::new("seed"));
    let layout = map::layout();
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, 14));
    buffer.set_style(buffer.area, palette.ratatui(Canvas));
    for tile in layout.tiles {
        let left = (tile.rect.left * f64::from(width) / layout.bounds.right) as u16;
        let right = (tile.rect.right * f64::from(width) / layout.bounds.right) as u16;
        let top = (tile.rect.top / 5.0) as u16;
        let bottom = (tile.rect.bottom / 5.0) as u16 + 1;
        let glyph = match tile.age.band {
            AgeBand::Recent => "#",
            AgeBand::Middle => ":",
            AgeBand::Old => ".",
            AgeBand::Unknown => "?",
        };
        for row in top..bottom {
            for col in left..right {
                let mark = if col == left { "|" } else { glyph };
                buffer[(col, row)]
                    .set_symbol(mark)
                    .set_style(palette.ratatui(tile.style));
            }
        }

        let label = match tile.id {
            TileId::Entry(id) => {
                let entry = seed.entry(id).unwrap();
                entry
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            }
            TileId::Group(_) => format!("+{}", tile.members.len()),
        };
        let (label, style) = if tile.id == TileId::Entry(snapshot::OLD) {
            (format!(">{label}"), palette.ratatui(Selection))
        } else {
            (label, palette.ratatui(tile.style))
        };
        buffer.set_stringn(
            left + 1,
            top + 1,
            label,
            usize::from(right - left - 1),
            style,
        );
    }
    buffer.set_string(0, 13, "! partial snapshot", palette.ratatui(Warning));
    buffer
}

fn symbols(buffer: &Buffer) -> Vec<&str> {
    buffer.content().iter().map(|cell| cell.symbol()).collect()
}

fn contrast(ink: [u8; 3], fill: [u8; 3]) -> f64 {
    let luminance = |rgb: [u8; 3]| {
        let [r, g, b] = rgb.map(|channel| {
            let normalized = f64::from(channel) / 255.0;
            if normalized <= 0.04045 {
                normalized / 12.92
            } else {
                ((normalized + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let a = luminance(ink);
    let b = luminance(fill);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn actual_rgb(color: Ansi) -> [u8; 3] {
    const XTERM_ANSI16: [[u8; 3]; 16] = [
        [0, 0, 0],
        [205, 0, 0],
        [0, 205, 0],
        [205, 205, 0],
        [0, 0, 238],
        [205, 0, 205],
        [0, 205, 205],
        [229, 229, 229],
        [127, 127, 127],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [92, 92, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    match color {
        Ansi::Rgb(RgbColor(r, g, b)) => [r, g, b],
        Ansi::Ansi(color) => XTERM_ANSI16[color as usize],
        Ansi::Ansi256(color) => match color.0 {
            0..=15 => XTERM_ANSI16[usize::from(color.0)],
            index @ 16..=231 => {
                let offset = index - 16;
                let steps = [0, 95, 135, 175, 215, 255];
                [offset / 36, offset / 6 % 6, offset % 6].map(|step| steps[usize::from(step)])
            }
            index => [8 + 10 * (index - 232); 3],
        },
    }
}

fn ratatui_rgb(color: Color) -> [u8; 3] {
    let ansi16 = match color {
        Color::Rgb(r, g, b) => return [r, g, b],
        Color::Indexed(index) => return actual_rgb(anstyle::Ansi256Color(index).into()),
        Color::Black => AnsiColor::Black,
        Color::Red => AnsiColor::Red,
        Color::Green => AnsiColor::Green,
        Color::Yellow => AnsiColor::Yellow,
        Color::Blue => AnsiColor::Blue,
        Color::Magenta => AnsiColor::Magenta,
        Color::Cyan => AnsiColor::Cyan,
        Color::Gray => AnsiColor::White,
        Color::DarkGray => AnsiColor::BrightBlack,
        Color::LightRed => AnsiColor::BrightRed,
        Color::LightGreen => AnsiColor::BrightGreen,
        Color::LightYellow => AnsiColor::BrightYellow,
        Color::LightBlue => AnsiColor::BrightBlue,
        Color::LightMagenta => AnsiColor::BrightMagenta,
        Color::LightCyan => AnsiColor::BrightCyan,
        Color::White => AnsiColor::BrightWhite,
        Color::Reset => panic!("a colored label must resolve to a concrete ink and fill"),
    };
    actual_rgb(ansi16.into())
}
