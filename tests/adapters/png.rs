use std::{collections::BTreeMap, io::Cursor};

use zdirstat::png_export::{PngColors, PngOptions, encode_png, write_png_file};

use super::*;

#[test]
fn decoded_png_matches_terminal_metric_clock_and_layout_in_both_themes() {
    let seed = mixed(MixedRevision::Initial);
    let options = PngOptions::default();
    let layout = Treemap::default()
        .layout(
            &seed,
            LayoutRequest {
                root: seed.root().id,
                metric: ByteMetric::Allocated,
                bounds: options.map_bounds(),
            },
        )
        .unwrap();
    let tile = |id| {
        layout
            .tiles
            .iter()
            .find(|tile| tile.id == TileId::Entry(id))
            .unwrap()
    };
    let day = tile(scenarios::DAY);
    let month = tile(scenarios::MONTH);
    let (terminal_layout, _, _) =
        terminal_view(&seed, seed.root().id, ByteMetric::Allocated, STANDARD, None);
    assert_eq!(layout.metric, terminal_layout.metric);
    for expected in [day, month] {
        assert!(
            terminal_layout
                .tiles
                .iter()
                .any(|tile| tile.id == expected.id
                    && tile.age == expected.age
                    && tile.weight == expected.weight)
        );
    }

    for theme in [Theme::Dark, Theme::Light] {
        let colors = |role| {
            let color = theme.png_style(role);
            PngColors {
                fill: color.fill,
                ink: color.ink,
            }
        };
        let mut encoded = Vec::new();
        encode_png(&mut encoded, &seed, &layout, options, colors).unwrap();
        let mut reader = ::png::Decoder::new(Cursor::new(encoded))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(
            (info.width, info.height, info.color_type),
            (1600, 1000, ::png::ColorType::Rgb)
        );
        reader.finish().unwrap();
        let metadata: BTreeMap<_, _> = reader
            .info()
            .utf8_text
            .iter()
            .map(|chunk| (chunk.keyword.as_str(), chunk.get_text().unwrap()))
            .collect();
        for (key, expected) in [
            ("Root", "mixed-fixture"),
            ("Total", "Allocated bytes / 36864 B known"),
            ("Coverage", "Coverage: partial"),
            ("Snapshot time", "2027-01-15T08:00:00Z"),
            (
                "Modification age",
                "Under 24h, 24h to 30d, Over 30d, Unknown",
            ),
        ] {
            assert_eq!(metadata[key], expected, "{key}");
        }
        let pixel = |x: u32, y: u32| {
            let offset = ((y * info.width + x) * 3) as usize;
            <[u8; 3]>::try_from(&pixels[offset..offset + 3]).unwrap()
        };
        assert_eq!(
            pixel(0, 0),
            if theme == Theme::Dark {
                [13, 20, 32]
            } else {
                [247, 249, 253]
            }
        );
        let legend_ink = colors(StyleRole::Text).ink;
        let swatch_ink = colors(StyleRole::Panel).ink;
        for (x, y) in [(32, 886), (800, 886), (32, 914), (800, 914)] {
            assert!((y..y + 16).any(|row| (x..x + 52).any(|col| pixel(col, row) == swatch_ink)));
            assert!(
                (y..y + 16).any(|row| (x + 68..x + 168).any(|col| pixel(col, row) == legend_ink))
            );
        }
        for tile in [day, month] {
            // The pinned default canvas uses a 32 px margin and 148 px header.
            let left = 32 + tile.rect.left.round() as u32;
            let top = 148 + tile.rect.top.round() as u32;
            let right = 32 + tile.rect.right.round() as u32;
            let bottom = 148 + tile.rect.bottom.round() as u32;
            let style = colors(tile.style);
            assert_eq!(pixel(left, top), colors(StyleRole::Rule).ink);
            assert_eq!(pixel(right - 1, bottom - 1), colors(StyleRole::Rule).ink);
            assert_eq!(pixel(right - 2, (top + bottom) / 2), style.fill);
            let raster_area = f64::from((right - left) * (bottom - top));
            let ideal = area(layout.bounds) / 9.0;
            // Snapping rounds two edges per dimension, changing each span by at most one pixel.
            assert!((raster_area - ideal).abs() <= f64::from(right - left + bottom - top + 1));
            assert!(
                (top + 11..top + 27)
                    .any(|y| (left + 11..left + 110).any(|x| pixel(x, y) == style.ink))
            );
            assert!(
                (bottom - 15..bottom - 1)
                    .any(|y| (left + 1..right - 1).any(|x| pixel(x, y) == style.ink))
            );
        }
        let fixture = DisposableTree::new().unwrap();
        let absent = fixture.root().join("absent/out.png");
        assert!(write_png_file(&absent, &seed, &layout, options, colors).is_err());
        assert!(!absent.exists());
    }
}
