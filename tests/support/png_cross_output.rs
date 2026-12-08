#![allow(
    dead_code,
    reason = "the shared fixtures also serve other integration tests"
)]

#[path = "disposable_tree.rs"]
mod disposable_tree;
#[path = "scenarios.rs"]
mod scenarios;
#[path = "snapshot.rs"]
mod snapshot;

use std::{io::Cursor, path::Path};

use zdirstat::{
    map::{
        CellRect, Glyphs, LayoutRequest, MapLayout, StyleRole, TerminalFrame, TerminalMetrics,
        TerminalText, TerminalViewport, TileDetails, TileId, Treemap,
    },
    palette::Theme,
    png_export::{PngColors, PngOptions, encode_png},
    snapshot::{ByteMetric, Bytes, Coverage},
};

#[test]
fn cross_output_mixed_fixture() {
    let snapshot = scenarios::mixed_snapshot(
        Path::new("mixed-fixture"),
        scenarios::MixedRevision::Initial,
    );
    let options = PngOptions::default();
    let metrics = TerminalMetrics::default();
    let clip = CellRect {
        left: 0,
        top: 0,
        right: 120,
        bottom: 40,
    };
    for (metric, amount, metric_name, dominant) in [
        (ByteMetric::Allocated, 36_864, "Allocated", scenarios::MIXED),
        (
            ByteMetric::Apparent,
            disposable_tree::SPARSE_BYTES + 4177,
            "Apparent",
            scenarios::SPARSE,
        ),
    ] {
        let request = LayoutRequest {
            root: snapshot.root().id,
            metric,
            bounds: options.map_bounds(),
        };
        let layout = Treemap::default().layout(&snapshot, request).unwrap();
        let cell_layout = metrics
            .treemap()
            .layout(
                &snapshot,
                LayoutRequest {
                    bounds: metrics.bounds(clip.width(), clip.height()),
                    ..request
                },
            )
            .unwrap();
        let frame = TerminalFrame::quantize(&cell_layout, metrics, TerminalViewport::new(clip));
        assert_eq!(layout.metric, metric);
        assert_eq!(cell_layout.metric, metric);
        assert_eq!(layout.tiles[0].weight, Bytes::Partial(amount));
        assert_eq!(cell_layout.tiles[0].weight, Bytes::Partial(amount));
        assert_eq!(snapshot.root().coverage, Coverage::Partial);

        let pixel_tile = |id| layout.tiles.iter().find(|tile| tile.id == id);
        for (id, band, coverage) in scenarios::AGE_CASES {
            let details = TileDetails::for_entry(&snapshot, id).unwrap();
            assert_eq!(details.entry.unwrap().coverage, coverage);
            assert_eq!(details.age.age.band, band);
            if let Some(tile) = pixel_tile(TileId::Entry(id)) {
                assert_eq!(tile.age, details.age.age);
            }
        }
        for cell in frame.tiles() {
            if let Some(pixel) = pixel_tile(cell.id) {
                let terminal = cell_layout
                    .tiles
                    .iter()
                    .find(|tile| tile.id == cell.id)
                    .unwrap();
                assert_eq!((pixel.weight, pixel.age), (terminal.weight, terminal.age));
            }
        }
        assert_eq!(layout.tiles[1].id, TileId::Entry(dominant));
        assert_eq!(cell_layout.tiles[1].id, TileId::Entry(dominant));

        for glyphs in [Glyphs::Ascii, Glyphs::Utf8] {
            let output =
                TerminalText { glyphs }.render(&snapshot, &cell_layout, &frame, clip, metric);
            assert!(output.starts_with("mixed-fixture\n"));
            assert!(output.contains(&format!("{metric_name}: {amount}+ B")));
            assert!(output.contains("Coverage: partial"));
            assert!(output.contains("Snapshot time: 2027-01-15T08:00:00Z"));
            assert!(!output.contains('\u{1b}'));
        }

        for theme in [Theme::Dark, Theme::Light] {
            let mut encoded = Vec::new();
            encode_png(
                &mut encoded,
                &snapshot,
                &layout,
                options.with_requested_metric(metric),
                |role| {
                    let style = theme.png_style(role);
                    PngColors {
                        ink: style.ink,
                        fill: style.fill,
                    }
                },
            )
            .unwrap();
            let mut reader = png::Decoder::new(Cursor::new(encoded)).read_info().unwrap();
            let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
            reader.next_frame(&mut pixels).unwrap();
            reader.finish().unwrap();
            let field = |key| {
                reader
                    .info()
                    .utf8_text
                    .iter()
                    .find(|chunk| chunk.keyword == key)
                    .unwrap()
                    .get_text()
                    .unwrap()
            };
            assert_eq!(field("Root"), "mixed-fixture");
            assert_eq!(field("Coverage"), "Coverage: partial");
            assert_eq!(field("Snapshot time"), "2027-01-15T08:00:00Z");
            assert_eq!(
                field("Total"),
                format!("{metric_name} bytes / {amount} B known")
            );
            assert_eq!(&pixels[..3], &theme.rgb(StyleRole::Canvas));
        }
    }
}
