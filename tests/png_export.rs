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

use zdirstat::{
    map::{AgeBand, Layout, StyleRole},
    png_export::{PngColors, PngOptions, Rgb, encode_png, write_png_file},
    snapshot::{ByteMetric, Snapshot},
};

#[derive(Clone, Copy)]
enum Theme {
    Dark,
    Light,
}

impl Theme {
    // Fixture for #15's PNG palette contract while its production adapter lands.
    fn colors(self, role: StyleRole) -> PngColors {
        let (canvas, panel, text, muted, rule, groups, group_ink) = match self {
            Self::Dark => (
                0x0d1420,
                0x182335,
                0xedf3ff,
                0xa7b9d3,
                0x415474,
                [0x63cdc1, 0x84b6f0, 0xbaa0f1, 0xc9df78, 0xeec08a],
                0x0e1721,
            ),
            Self::Light => (
                0xf7f9fd,
                0xe7eef8,
                0x13243d,
                0x475c79,
                0x8097b8,
                [0x1c6d65, 0x365e90, 0x684d91, 0x52661b, 0x80542d],
                0xffffff,
            ),
        };
        let (fill, ink) = match role {
            StyleRole::Canvas => (canvas, text),
            StyleRole::Panel => (panel, text),
            StyleRole::Text => (canvas, text),
            StyleRole::Muted => (canvas, muted),
            StyleRole::Rule => (canvas, rule),
            StyleRole::SiblingGroup(id) => (groups[(id.0 % 5) as usize], group_ink),
            _ => unreachable!("role {role:?} is not in the PNG fixture"),
        };
        let rgb = |hex: u32| [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8];
        PngColors {
            fill: rgb(fill),
            ink: rgb(ink),
        }
    }
}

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
        theme.colors(role)
    })
    .unwrap();
    png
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
            image.text["Modification age"],
            "Under 24h, 24h to 30d, Over 30d, Unknown"
        );
        assert_eq!(
            image.text["Summary"],
            "Unknown sizes: 1  |  Grouped items: 2  |  Groups: 1"
        );

        let docs = theme.colors(StyleRole::SiblingGroup(snapshot::DOCS));
        let archive = theme.colors(StyleRole::SiblingGroup(snapshot::ARCHIVE));
        let grouped = theme.colors(StyleRole::SiblingGroup(snapshot::TINY));
        let rule = theme.colors(StyleRole::Rule).ink;
        assert_eq!(image.pixel(0, 0), theme.colors(StyleRole::Canvas).fill);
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
        assert!(image.color_in(43, 159, 112, 16, docs.ink)); // old.dat
        assert!(image.color_in(43, 183, 64, 16, docs.ink)); // 40 B
        assert!(image.color_in(32, 860, 250, 16, theme.colors(StyleRole::Text).ink));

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
    let image = decode(&render(&snapshot, &layout, options, Theme::Dark));

    let archive = Theme::Dark.colors(StyleRole::SiblingGroup(snapshot::ARCHIVE));
    let canvas = Theme::Dark.colors(StyleRole::Canvas);
    assert_eq!(image.size, (480, 240));
    assert_eq!(image.pixel(464, 100), canvas.fill);
    assert_eq!(image.pixel(420, 110), archive.fill);
    assert!(!image.color_in(409, 80, 21, 64, archive.ink));
    assert!(image.color_in(409, 148, 21, 7, archive.ink));
    assert_eq!(
        image.text["Summary"],
        "Unknown sizes: 1  |  Grouped items: 2  |  Groups: 1"
    );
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
    let panel = Theme::Light.colors(StyleRole::Panel);
    assert!(image.color_in(32, 86, 160, 8, Theme::Light.colors(StyleRole::Muted).ink));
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
fn rejects_invalid_sizes_and_failed_exports_without_replacing_a_good_file() {
    for size in [(0, 1000), (479, 240), (480, 239), (8193, 480), (8192, 8192)] {
        assert!(PngOptions::new(size.0, size.1).is_err());
    }
    assert!(PngOptions::new(4096, 4096).is_ok());

    let snapshot = snapshot::snapshot(Path::new("seed"));
    let mut layout = map::layout();
    let options = PngOptions::new(480, 240).unwrap();
    let color = |role| Theme::Dark.colors(role);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("result.png");
    fs::write(&path, b"previous content").unwrap();
    write_png_file(&path, &snapshot, &layout, options, color).unwrap();
    let good = fs::read(&path).unwrap();
    assert_eq!(decode(&good).size, (480, 240));

    let missing = temp.path().join("missing").join("result.png");
    for bad in [temp.path(), &missing] {
        let error = write_png_file(bad, &snapshot, &layout, options, color).unwrap_err();
        assert!(error.to_string().contains(&bad.display().to_string()));
    }

    layout.tiles[3].rect.left = f64::NAN;
    assert_eq!(
        write_png_file(&path, &snapshot, &layout, options, color)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(fs::read(&path).unwrap(), good);
    assert_eq!(temp.path().read_dir().unwrap().count(), 1);
}
