#[path = "support/map.rs"]
mod map;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Cursor},
    path::Path,
};

#[cfg(any(unix, windows))]
use std::ffi::OsString;

use font8x8::{BASIC_FONTS, LATIN_FONTS, UnicodeFonts};
use zdirstat::{
    map::{
        AgeBand, CellRect, Glyphs, Layout, LayoutRequest, MapLayout, StyleRole, TerminalFrame,
        TerminalMetrics, TerminalText, TerminalViewport, TileId, Treemap,
    },
    palette::Theme,
    png_export::{PngOptions, Rgb, encode_png, write_png_file},
    snapshot::{ByteMetric, Bytes, Coverage, Snapshot},
};

#[derive(Debug, PartialEq, Eq)]
struct Image {
    size: (u32, u32),
    pixels: Vec<u8>,
    text: BTreeMap<String, String>,
}

impl Image {
    fn pixel(&self, x: u32, y: u32) -> Rgb {
        let offset = (y * self.size.0 + x) as usize * 3;
        self.pixels[offset..offset + 3].try_into().unwrap()
    }

    fn color_in(&self, x: u32, y: u32, width: u32, height: u32, color: Rgb) -> bool {
        (y..y + height).any(|row| (x..x + width).any(|col| self.pixel(col, row) == color))
    }

    fn assert_text(&self, x: u32, y: u32, scale: u32, text: &str, ink: Rgb, background: Rgb) {
        for (index, ch) in text.chars().enumerate() {
            let glyph = BASIC_FONTS.get(ch).or_else(|| LATIN_FONTS.get(ch)).unwrap();
            for row in 0..8 * scale {
                for col in 0..8 * scale {
                    let bits = glyph[(row / scale) as usize];
                    let expected = if bits & (1 << (col / scale)) != 0 {
                        ink
                    } else {
                        background
                    };
                    assert_eq!(
                        self.pixel(x + index as u32 * 8 * scale + col, y + row),
                        expected,
                        "glyph {ch:?} at index {index}, pixel {col},{row} of {text:?}"
                    );
                }
            }
        }
    }
}

fn decode(png: &[u8]) -> Image {
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    reader.finish().unwrap();
    let text = reader
        .info()
        .utf8_text
        .iter()
        .map(|chunk| (chunk.keyword.clone(), chunk.get_text().unwrap()))
        .collect();
    Image {
        size: (info.width, info.height),
        pixels,
        text,
    }
}

fn render(snapshot: &Snapshot, layout: &Layout, options: PngOptions, theme: Theme) -> Vec<u8> {
    let mut png = Vec::new();
    encode_png(&mut png, snapshot, layout, options, |role| {
        theme.png_style(role)
    })
    .unwrap();
    png
}

#[test]
fn production_adapters_agree_on_the_seed_snapshot() {
    let snapshot = snapshot::snapshot(Path::new("seed"));
    let options = PngOptions::default();
    let metrics = TerminalMetrics::default();
    let clip = CellRect {
        left: 0,
        top: 0,
        right: 120,
        bottom: 40,
    };
    for (metric, name, total) in [
        (ByteMetric::Allocated, "Allocated", 80),
        (ByteMetric::Apparent, "Apparent", 156),
    ] {
        let pixel_request = LayoutRequest {
            root: snapshot.root().id,
            metric,
            bounds: options.map_bounds(),
        };
        let pixels = Treemap::default().layout(&snapshot, pixel_request).unwrap();
        let terminal = metrics
            .treemap()
            .layout(
                &snapshot,
                LayoutRequest {
                    bounds: metrics.bounds(clip.width(), clip.height()),
                    ..pixel_request
                },
            )
            .unwrap();
        let frame = TerminalFrame::quantize(&terminal, metrics, TerminalViewport::new(clip));
        assert_eq!(pixels.metric, metric);
        assert_eq!(terminal.metric, metric);
        assert_eq!(pixels.tiles[0].weight, Bytes::Partial(total));
        assert_eq!(terminal.tiles[0].weight, Bytes::Partial(total));
        assert_eq!(pixels.tiles[1].id, TileId::Entry(snapshot::DOCS));
        assert_eq!(terminal.tiles[1].id, pixels.tiles[1].id);
        for (id, band) in [
            (snapshot::OLD, AgeBand::Old),
            (snapshot::RECENT, AgeBand::Recent),
            (snapshot::ARCHIVE, AgeBand::Middle),
        ] {
            let id = TileId::Entry(id);
            let png_tile = pixels.tiles.iter().find(|tile| tile.id == id).unwrap();
            let terminal_tile = terminal.tiles.iter().find(|tile| tile.id == id).unwrap();
            assert_eq!(png_tile.age.band, band);
            assert_eq!(
                (png_tile.weight, png_tile.age),
                (terminal_tile.weight, terminal_tile.age)
            );
            assert!(frame.tiles().iter().any(|cell| cell.id == id));
        }

        let image = decode(&render(&snapshot, &pixels, options, Theme::Dark));
        assert_eq!(
            image.text["Total"],
            format!("{name} bytes / {total} B known")
        );
        for glyphs in [Glyphs::Ascii, Glyphs::Utf8] {
            let stdout = TerminalText { glyphs }.render(&snapshot, &terminal, &frame, clip, metric);
            assert!(stdout.starts_with(&format!("Root: {}\n", image.text["Root"])));
            assert!(stdout.contains(&format!("{name}: {total}+ B")));
            assert!(stdout.contains(&image.text["Coverage"]));
            assert!(stdout.contains(&format!("Snapshot time: {}", image.text["Snapshot time"])));
        }
    }
}

#[test]
fn decodes_both_themes_with_shared_geometry_metadata_and_age_patterns() {
    let snapshot = snapshot::snapshot(Path::new("seed"));
    let layout = map::layout();
    let options = PngOptions::default();
    assert_eq!(options.dimensions(), (1600, 1000));
    let bounds = options.map_bounds();
    assert_eq!((bounds.right, bounds.bottom), (1536.0, 684.0));

    for (theme, reference) in [
        (Theme::Dark, "treemap-dark.png"),
        (Theme::Light, "treemap-light.png"),
    ] {
        let png = render(&snapshot, &layout, options, theme);
        let image = decode(&png);
        assert_eq!(image.size, options.dimensions());
        assert_eq!(image.text["Root"], "seed");
        assert_eq!(image.text["Total"], "Allocated bytes / 80 B known");
        assert_eq!(image.text["Coverage"], "Coverage: partial");
        assert_eq!(image.text["Snapshot time"], "2027-01-15T08:00:00Z");
        assert_eq!(
            image.text["Directory age source"],
            "Newest indexed file modification"
        );
        assert_eq!(
            image.text["Modification age"],
            "Under 24h, 24h to 30d, Over 30d, Unknown"
        );
        assert_eq!(
            image.text["Summary"],
            "Unknown sizes: 1  |  Grouped items: 2  |  Groups: 1"
        );

        let docs = theme.png_style(StyleRole::SiblingGroup(snapshot::DOCS));
        let archive = theme.png_style(StyleRole::SiblingGroup(snapshot::ARCHIVE));
        let grouped = theme.png_style(StyleRole::SiblingGroup(snapshot::TINY));
        let rule = theme.png_style(StyleRole::Rule).ink;
        let canvas = theme.png_style(StyleRole::Canvas);
        let panel = theme.png_style(StyleRole::Panel);
        let muted = theme.png_style(StyleRole::Muted).ink;
        assert_eq!(image.pixel(0, 0), canvas.fill);
        // The 48:24:8 byte split snaps to 922:460:154 pixels. The
        // directory's 40:8 split snaps to 570:114. Both pairs share edges.
        for (x, expected) in [
            (32, rule),
            (33, docs.fill),
            (952, docs.fill),
            (953, rule),
            (954, rule),
            (955, archive.fill),
            (1412, archive.fill),
            (1413, rule),
            (1414, rule),
            (1415, grouped.fill),
            (1566, grouped.fill),
            (1567, rule),
        ] {
            assert_eq!(image.pixel(x, 400), expected, "at x={x}");
        }
        assert_eq!(image.pixel(500, 717), rule);
        assert_eq!(image.pixel(500, 718), rule);
        assert_eq!(image.pixel(500, 719), docs.fill);
        image.assert_text(43, 159, 2, "old.dat", docs.ink, docs.fill);
        image.assert_text(43, 183, 2, "40 B", docs.ink, docs.fill);
        image.assert_text(1425, 159, 2, "Other: 2", grouped.ink, grouped.fill);
        image.assert_text(32, 92, 2, "Coverage: partial", muted, canvas.fill);
        image.assert_text(
            32,
            856,
            2,
            "Newest indexed file modification",
            canvas.ink,
            canvas.fill,
        );
        image.assert_text(868, 914, 2, "Unknown", canvas.ink, canvas.fill);
        image.assert_text(32, 948, 2, &image.text["Summary"], muted, canvas.fill);
        for x in 0..48 {
            assert_eq!(
                image.pixel(800 + x, 920),
                if x / 2 % 6 < 3 { panel.ink } else { panel.fill }
            );
        }

        // Recover painted dimensions from decoded scan lines, including each
        // tile's two one-pixel strokes. Each quantized edge moves by at most
        // half a pixel, so each tile's dimensions can change by at most one.
        let span = |color| (32..1568).filter(|&x| image.pixel(x, 400) == color).count() + 2;
        let height = |start, end| {
            (start..end)
                .filter(|&y| image.pixel(500, y) != rule)
                .count()
                + 2
        };
        let (old_height, recent_height) = (height(148, 718), height(718, 832));
        let (docs_width, archive_width, group_width) =
            (span(docs.fill), span(archive.fill), span(grouped.fill));
        assert_eq!(docs_width + archive_width + group_width, 1536);
        assert_eq!(old_height + recent_height, 684);
        let scale_x = bounds.right / 80.0;
        let scale_y = bounds.bottom / 60.0;
        for (width, height, ideal_width, ideal_height) in [
            (docs_width, old_height, 48.0 * scale_x, 50.0 * scale_y),
            (docs_width, recent_height, 48.0 * scale_x, 10.0 * scale_y),
            (archive_width, 684, 24.0 * scale_x, bounds.bottom),
            (group_width, 684, 8.0 * scale_x, bounds.bottom),
        ] {
            let area_error = ((width * height) as f64 - ideal_width * ideal_height).abs();
            assert!(area_error <= ideal_width + ideal_height + 1.0);
        }

        let sample = |x, y, width, height, ink| {
            (y..y + height)
                .map(|row| {
                    (x..x + width)
                        .filter(|&col| image.pixel(col, row) == ink)
                        .count()
                })
                .sum::<usize>()
        };
        let old = sample(33, 703, 48, 14, docs.ink);
        let recent = sample(33, 817, 48, 14, docs.ink);
        let middle = sample(955, 817, 48, 14, archive.ink);
        assert!(recent > middle && middle > old && old > 0);

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("docs/mockups")
            .join(reference);
        if std::env::var_os("UPDATE_PNG_REFERENCES").is_some() {
            fs::write(&path, &png).unwrap();
        }
        assert_eq!(
            png,
            render(&snapshot, &layout, options, theme),
            "deterministic encoding"
        );
        let reference = decode(&fs::read(path).unwrap());
        assert_eq!(image.size, reference.size);
        assert!(
            image.pixels == reference.pixels,
            "decoded pixel reference changed"
        );
        assert_eq!(image.text, reference.text);
    }
}

#[test]
fn clips_edges_and_suppresses_small_labels_without_losing_age_or_groups() {
    let snapshot = snapshot::snapshot(Path::new("seed"));
    let mut layout = map::layout();
    let options = PngOptions::new(480, 240).unwrap();
    layout.tiles[0].rect.right = 120.0;
    layout.tiles[3].age.band = AgeBand::Unknown;
    layout.tiles[3].rect.left = 70.0;
    layout.tiles[3].rect.right = 74.0;
    layout.tiles[4].rect.left = 79.999;
    for theme in [Theme::Dark, Theme::Light] {
        let image = decode(&render(&snapshot, &layout, options, theme));
        let archive = theme.png_style(StyleRole::SiblingGroup(snapshot::ARCHIVE));
        let canvas = theme.png_style(StyleRole::Canvas);
        assert_eq!(image.size, (480, 240));
        assert_eq!(image.pixel(464, 100), canvas.fill);
        assert_eq!(image.pixel(420, 110), archive.fill);
        assert!(!image.color_in(409, 80, 21, 64, archive.ink));
        for x in 409..429 {
            let expected = if (x - 409) % 6 < 3 {
                archive.ink
            } else {
                archive.fill
            };
            assert_eq!(image.pixel(x, 151), expected);
        }
        assert_eq!(
            image.text["Summary"],
            "Unknown sizes: 1  |  Grouped items: 2  |  Groups: 1"
        );
        image.assert_text(
            16,
            214,
            1,
            &image.text["Summary"],
            theme.png_style(StyleRole::Muted).ink,
            canvas.fill,
        );
    }
}

#[test]
fn empty_map_keeps_the_apparent_metric_and_readable_legend() {
    let snapshot = snapshot::snapshot(Path::new("wide-界-e\u{301}-\n"));
    let mut layout = map::layout();
    layout.metric = ByteMetric::Apparent;
    layout.tiles.clear();

    let image = decode(&render(
        &snapshot,
        &layout,
        PngOptions::new(480, 240).unwrap(),
        Theme::Light,
    ));
    let panel = Theme::Light.png_style(StyleRole::Panel);
    assert!(image.color_in(32, 86, 160, 8, Theme::Light.png_style(StyleRole::Muted).ink));
    assert_eq!(image.pixel(400, 120), panel.fill);
    assert!(image.color_in(16, 197, 26, 8, panel.ink)); // Old
    assert!(image.color_in(240, 197, 26, 8, panel.ink)); // Unknown
    assert_ne!(
        (16..42).map(|x| image.pixel(x, 200)).collect::<Vec<_>>(),
        (240..266).map(|x| image.pixel(x, 200)).collect::<Vec<_>>(),
    );
    assert_eq!(image.text["Root"], "wide-界-e\u{301}-\\n");
    assert_eq!(image.text["Total"], "Apparent bytes / 156 B known");
    let fallback = PngOptions::new(480, 240)
        .unwrap()
        .with_requested_metric(ByteMetric::Allocated);
    let fallback = decode(&render(&snapshot, &layout, fallback, Theme::Light));
    assert_eq!(
        fallback.text["Total"],
        "Apparent bytes (fallback) / 156 B known"
    );
    assert_eq!(
        image.text["Summary"],
        "Unknown sizes: 0  |  Grouped items: 0  |  Groups: 0"
    );
}

#[test]
fn decodes_readable_unicode_and_control_escapes_without_clipping_an_escape() {
    let options = PngOptions::new(480, 240).unwrap();
    let theme = Theme::Dark;
    let canvas = theme.png_style(StyleRole::Canvas);
    let layout = map::layout();
    let prefix = "a".repeat(24);
    let clipped = format!("{prefix}界-rest");
    for (path, metadata, pixels) in [
        (
            "界e\u{301}\n\u{202e}",
            "界e\u{301}\\n\\u{202e}",
            "\\u{754c}e\\u{301}\\n\\u{202e}",
        ),
        ("海", "海", "\\u{6d77}"),
        (r"before\n", r"before\\n", r"before\\n"),
        (&clipped, &clipped, &format!("{prefix}...")),
    ] {
        let snapshot = snapshot::snapshot(Path::new(path));
        let image = decode(&render(&snapshot, &layout, options, theme));
        assert_eq!(image.text["Root"], metadata);
        image.assert_text(16, 11, 2, pixels, canvas.ink, canvas.fill);
        let right = 16 + pixels.chars().count() as u32 * 16;
        assert!(!image.color_in(right, 11, 480 - right, 16, canvas.ink));
    }
}

#[cfg(any(unix, windows))]
#[test]
fn distinguishes_native_encoding_errors_from_each_other_and_from_literal_text() {
    #[cfg(unix)]
    let roots = {
        use std::os::unix::ffi::OsStringExt;
        [
            (
                OsString::from_vec(b"bad-\x80".to_vec()),
                "bad-\\x80",
                "bad-\\x80",
            ),
            (
                OsString::from_vec(b"bad-\x81".to_vec()),
                "bad-\\x81",
                "bad-\\x81",
            ),
            (
                OsString::from("bad-\u{fffd}"),
                "bad-\u{fffd}",
                "bad-\\u{fffd}",
            ),
            (OsString::from(r"bad-\x80"), r"bad-\\x80", r"bad-\\x80"),
        ]
    };
    #[cfg(windows)]
    let roots = {
        use std::os::windows::ffi::OsStringExt;
        let native = |surrogate| {
            OsString::from_wide(&[
                b'b' as u16,
                b'a' as u16,
                b'd' as u16,
                b'-' as u16,
                surrogate,
            ])
        };
        [
            (native(0xd800), r"bad-\u{d800}", r"bad-\u{d800}"),
            (native(0xd801), r"bad-\u{d801}", r"bad-\u{d801}"),
            (
                OsString::from("bad-\u{fffd}"),
                "bad-\u{fffd}",
                r"bad-\u{fffd}",
            ),
            (
                OsString::from(r"bad-\u{d800}"),
                r"bad-\\u{d800}",
                r"bad-\\u{d800}",
            ),
        ]
    };
    let options = PngOptions::new(480, 240).unwrap();
    let canvas = Theme::Light.png_style(StyleRole::Canvas);
    for (path, metadata, pixels) in roots {
        let snapshot = snapshot::snapshot(Path::new(&path));
        let image = decode(&render(&snapshot, &map::layout(), options, Theme::Light));
        assert_eq!(image.text["Root"], metadata);
        image.assert_text(16, 11, 2, pixels, canvas.ink, canvas.fill);
    }
}

#[test]
fn renders_complete_and_unobserved_coverage_on_both_themes() {
    let seed = snapshot::snapshot(Path::new("seed"));
    let layout = map::layout();
    let options = PngOptions::new(480, 240).unwrap();
    for (coverage, legend) in [
        (Coverage::Complete, "Coverage: complete"),
        (Coverage::Unobserved, "Coverage: unobserved"),
    ] {
        let mut entries = seed.entries().cloned().collect::<Vec<_>>();
        entries
            .iter_mut()
            .find(|entry| entry.id == seed.root().id)
            .unwrap()
            .coverage = coverage;
        let snapshot = Snapshot::new(
            seed.root().id,
            entries,
            seed.times(),
            seed.attribution(),
            vec![],
        )
        .unwrap();
        for theme in [Theme::Dark, Theme::Light] {
            let canvas = theme.png_style(StyleRole::Canvas);
            let image = decode(&render(&snapshot, &layout, options, theme));
            assert_eq!(image.text["Coverage"], legend);
            image.assert_text(
                16,
                46,
                1,
                legend,
                theme.png_style(StyleRole::Muted).ink,
                canvas.fill,
            );
        }
    }
}

#[test]
fn rejects_invalid_sizes_and_failed_exports_without_replacing_a_good_file() {
    for size in [(0, 1000), (479, 240), (480, 239), (8193, 480), (8192, 8192)] {
        assert!(PngOptions::new(size.0, size.1).is_err());
    }
    assert!(PngOptions::new(4096, 4096).is_ok());

    let snapshot = snapshot::snapshot(Path::new("seed"));
    let mut layout = map::layout();
    let options = PngOptions::new(480, 240).unwrap();
    let color = |role| Theme::Dark.png_style(role);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("result.png");
    fs::write(&path, b"previous content").unwrap();
    write_png_file(&path, &snapshot, &layout, options, color).unwrap();
    let good = fs::read(&path).unwrap();
    assert_eq!(decode(&good).size, (480, 240));

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(write_png_file(&path, &snapshot, &layout, options, color).is_err());
        drop(locked);
        assert_eq!(fs::read(&path).unwrap(), good);
    }

    let occupied = temp.path().join("occupied.png");
    fs::create_dir(&occupied).unwrap();
    let occupant = occupied.join("existing");
    fs::write(&occupant, b"existing contents").unwrap();
    let missing = temp.path().join("missing").join("result.png");
    for bad in [&occupied, &missing] {
        let error = write_png_file(bad, &snapshot, &layout, options, color).unwrap_err();
        assert!(error.to_string().contains(&format!("{bad:?}")));
    }
    assert_eq!(fs::read(occupant).unwrap(), b"existing contents");
    assert_eq!(occupied.read_dir().unwrap().count(), 1);

    layout.tiles[3].rect.left = f64::NAN;
    assert_eq!(
        write_png_file(&path, &snapshot, &layout, options, color)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(fs::read(&path).unwrap(), good);
    assert_eq!(temp.path().read_dir().unwrap().count(), 2);
}
