#[path = "support/map.rs"]
mod map;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::{collections::HashSet, env, ffi::OsStr, io, io::Write, path::Path, process};

use anstyle::{AnsiColor, Color as Ansi, RgbColor};
use clap_builder::{Arg, Command};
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
fn size_bands_remain_distinct_in_sixteen_color_terminals() {
    use zdirstat::util::format::SizeColor;
    for theme in [Theme::Dark, Theme::Light] {
        let palette = TerminalPalette {
            theme,
            depth: Ansi16,
        };
        let colors = [
            SizeColor::Blue,
            SizeColor::Green,
            SizeColor::Yellow,
            SizeColor::Red,
        ]
        .map(|band| palette.size_ratatui(band).fg.unwrap());
        assert_eq!(colors.into_iter().collect::<HashSet<_>>().len(), 4);
        assert!(!colors.contains(&Color::Reset));
    }
}

#[test]
fn size_number_palettes_use_inverse_surfaces_and_readable_ink() {
    use zdirstat::util::format::SizeColor;
    for theme in [Theme::Dark, Theme::Light] {
        for depth in [TrueColor, Ansi256] {
            let palette = TerminalPalette { theme, depth };
            for band in [
                SizeColor::Blue,
                SizeColor::Green,
                SizeColor::Yellow,
                SizeColor::Red,
            ] {
                let style = palette.size_ratatui(band);
                let ink = actual_rgb(ratatui_ansi(style.fg.unwrap()));
                let fill = actual_rgb(ratatui_ansi(style.bg.unwrap()));
                assert_eq!(
                    fill,
                    if theme == Theme::Dark {
                        [255, 255, 255]
                    } else {
                        [0, 0, 0]
                    }
                );
                assert!(contrast(ink, fill) >= 4.5, "{theme:?} {depth:?} {band:?}");
            }
        }
    }
}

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
                let style = palette.ratatui(role);
                let ink = ratatui_ansi(style.fg.unwrap());
                let fill = ratatui_ansi(style.bg.unwrap());
                let label = format!("{role:?}");
                let ansi = palette.anstyle(role);
                let streamed = stream_text(
                    palette,
                    ColorChoice::Auto,
                    &format!("{ansi}{label}{ansi:#}"),
                );
                let expected_colors = format!("{}{}", sgr_color(ink, false), sgr_color(fill, true));
                assert!(
                    streamed.ends_with(&format!("{expected_colors}{label}\x1b[0m")),
                    "{theme:?} {depth:?} {role:?}: {streamed:?}"
                );
                let (ink, fill) = (actual_rgb(ink), actual_rgb(fill));
                let ratio = contrast(ink, fill);
                assert!(ratio >= 4.5, "{theme:?} {depth:?} {role:?} {ratio:.2}:1");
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
                assert_eq!(row_text(&buffer, 1, 1, 8), ">old.dat");
                assert!(
                    selected
                        .modifier
                        .contains(Modifier::UNDERLINED | Modifier::BOLD)
                );
                assert_eq!(row_text(&buffer, 0, 13, 18), "! partial snapshot");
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
    let focus = colored.anstyle(Focus);
    let warning = colored.anstyle(Warning);
    let line = format!("{focus}>old.dat{focus:#}\n{warning}! partial snapshot{warning:#}\n");
    for (choice, tty, no_color) in [
        (ColorChoice::Auto, false, None),
        (ColorChoice::Never, true, None),
        (ColorChoice::Auto, true, Some(OsStr::new("1"))),
    ] {
        let plain = TerminalPalette {
            theme,
            depth: ColorDepth::resolve(
                choice,
                tty,
                Some(OsStr::new("xterm-256color")),
                Some(OsStr::new("truecolor")),
                no_color,
            ),
        };
        assert_eq!(
            stream_text(plain, choice, &line),
            ">old.dat\n! partial snapshot\n"
        );
    }
}

#[test]
fn automatic_policy_strips_output_on_a_real_stdout_pipe() {
    const PROBE: &str = "ZDIRSTAT_PALETTE_TEST_STDOUT_PIPE";
    if env::var_os(PROBE).is_some() {
        let choice = ColorChoice::Auto;
        let stdout = io::stdout();
        let depth = ColorDepth::for_stream(choice, &stdout);
        assert_eq!(depth, Monochrome);
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth,
        };
        let mut stream = palette.stream(stdout, choice);
        writeln!(stream, "\x1b[1;33m! partial snapshot (stdout pipe)\x1b[0m").unwrap();
        return;
    }

    let output = process::Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "automatic_policy_strips_output_on_a_real_stdout_pipe",
            "--nocapture",
        ])
        .env(PROBE, "1")
        .env_remove("NO_COLOR")
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("! partial snapshot (stdout pipe)"));
    assert!(!stdout.contains('\x1b'));
}

#[test]
fn clap_renders_styled_and_plain_help_through_the_palette() {
    let plain = TerminalPalette {
        theme: Theme::Dark,
        depth: Monochrome,
    };
    let expected = help(plain);
    assert!(expected.contains("Usage: render"));
    assert!(expected.contains("--scan <PATH>"));
    assert!(expected.contains("Directory to scan"));
    assert!(!expected.contains('\x1b'));

    for theme in [Theme::Dark, Theme::Light] {
        for depth in [TrueColor, Ansi256, Ansi16] {
            let palette = TerminalPalette { theme, depth };
            let output = stream_text(palette, ColorChoice::Auto, &help(palette));
            for (role, label) in [(Focus, "Usage:"), (Text, "--scan"), (Muted, "<PATH>")] {
                let style = palette.ratatui(role);
                let ink = sgr_color(ratatui_ansi(style.fg.unwrap()), false);
                let fill = sgr_color(ratatui_ansi(style.bg.unwrap()), true);
                assert!(
                    output.contains(&format!("{ink}{fill}{label}")),
                    "{theme:?} {depth:?} {role:?}: {output:?}"
                );
            }
            assert_eq!(stream_text(plain, ColorChoice::Never, &output), expected);
        }
    }
}

fn help(palette: TerminalPalette) -> String {
    Command::new("render")
        .about("Render a local disk map")
        .arg(
            Arg::new("scan")
                .long("scan")
                .value_name("PATH")
                .help("Directory to scan"),
        )
        .styles(palette.clap_styles())
        .render_help()
        .ansi()
        .to_string()
}

fn stream_text(palette: TerminalPalette, choice: ColorChoice, text: &str) -> String {
    let mut stream = palette.stream(Vec::new(), choice);
    stream.write_all(text.as_bytes()).unwrap();
    String::from_utf8(stream.into_inner()).unwrap()
}

// Build the expected SGR bytes from Ratatui's colors using the terminal protocol.
fn sgr_color(color: Ansi, background: bool) -> String {
    let offset = if background { 10 } else { 0 };
    let channel = 38 + offset;
    match color {
        Ansi::Rgb(RgbColor(r, g, b)) => format!("\x1b[{channel};2;{r};{g};{b}m"),
        Ansi::Ansi256(index) => format!("\x1b[{channel};5;{}m", index.0),
        Ansi::Ansi(color) => {
            let index = color as u8;
            let base = if index < 8 { 30 } else { 90 };
            format!("\x1b[{}m", base + index % 8 + offset)
        }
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

fn row_text(buffer: &Buffer, start: u16, row: u16, len: u16) -> String {
    (start..start + len)
        .map(|column| buffer[(column, row)].symbol())
        .collect()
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

fn ratatui_ansi(color: Color) -> Ansi {
    let ansi16 = match color {
        Color::Rgb(r, g, b) => return RgbColor(r, g, b).into(),
        Color::Indexed(index) => return anstyle::Ansi256Color(index).into(),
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
    ansi16.into()
}
