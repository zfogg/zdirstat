#[path = "support/snapshot.rs"]
mod seed;

use std::{
    ffi::OsStr,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use unicode_width::UnicodeWidthStr;
use zdirstat::{
    map::{
        AgeBand, CellRect, Glyphs, Layout, LayoutRect, LayoutRequest, MapLayout, StyleRole,
        TerminalFrame, TerminalMetrics, TerminalText, TerminalViewport, TileDetails, TileId,
        Treemap, escape_label,
    },
    snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, EntryId, Snapshot},
};

fn clip(columns: u16, rows: u16) -> CellRect {
    CellRect {
        left: 0,
        top: 0,
        right: columns,
        bottom: rows,
    }
}

fn terminal_map(snapshot: &Snapshot, columns: u16, rows: u16, metrics: TerminalMetrics) -> Layout {
    metrics
        .treemap()
        .layout(
            snapshot,
            LayoutRequest {
                root: snapshot.root().id,
                metric: ByteMetric::Allocated,
                bounds: metrics.bounds(columns, rows),
            },
        )
        .unwrap()
}

fn ascii_render(snapshot: &Snapshot, clip: CellRect) -> String {
    let metrics = TerminalMetrics::default();
    let layout = terminal_map(snapshot, clip.width(), clip.height(), metrics);
    let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
    TerminalText {
        glyphs: Glyphs::Ascii,
    }
    .render(snapshot, &layout, &frame, clip, ByteMetric::Allocated)
}

#[test]
fn size_numbers_keep_units_plain_in_terminal_map_and_metadata() {
    use zdirstat::{
        palette::{ColorDepth, TerminalPalette, Theme},
        util::format::SizeColor,
    };
    let snapshot = seed::snapshot(Path::new("fixture"));
    let clip = clip(100, 30);
    let metrics = TerminalMetrics::default();
    let layout = terminal_map(&snapshot, clip.width(), clip.height(), metrics);
    let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
    let painter = TerminalText {
        glyphs: Glyphs::Ascii,
    };
    let rows = painter.paint(&snapshot, &layout, &frame, clip);
    let mut digits = 0;
    for row in &rows {
        for cell in row {
            if cell.size_color.is_some() {
                assert!(cell.symbol.chars().all(|c| c.is_ascii_digit() || c == '.'));
                digits += 1;
            }
            if cell.symbol == "B" || cell.symbol == "+" {
                assert_eq!(cell.size_color, None);
            }
        }
    }
    assert!(digits > 0);
    for theme in [Theme::Light, Theme::Dark] {
        let palette = TerminalPalette {
            theme,
            depth: ColorDepth::TrueColor,
        };
        let output = painter.render_styled(
            &snapshot,
            &layout,
            &frame,
            clip,
            ByteMetric::Allocated,
            (
                |role| palette.anstyle(role),
                |color| palette.size_anstyle(color),
            ),
        );
        let ink = palette.size_anstyle(SizeColor::Blue);
        assert!(
            output.contains(&format!("Allocated: {ink}80{ink:#}+ B")),
            "{output:?}"
        );
    }
    let plain = painter.render(&snapshot, &layout, &frame, clip, ByteMetric::Allocated);
    assert!(!plain.contains('\x1b'));
    assert!(plain.contains("Allocated: 80+ B"));
}

#[test]
fn plain_output_reports_root_coverage_and_precise_reference_time() {
    let seed = seed::snapshot(Path::new("seed-界-\u{1b}\u{7}\n"));
    let mut times = seed.times();
    times.reference_at = UNIX_EPOCH + Duration::from_millis(1_800_000_000_125);
    for (coverage, label) in [
        (Coverage::Partial, "partial"),
        (Coverage::Complete, "complete"),
    ] {
        let entries = seed.entries().cloned().map(|mut entry| {
            if entry.id == seed.root().id {
                entry.coverage = coverage;
            }
            entry
        });
        let snapshot = Snapshot::new(
            seed.root().id,
            entries,
            times,
            seed.attribution(),
            Vec::new(),
        )
        .unwrap();
        let text = ascii_render(&snapshot, clip(80, 24));
        assert!(text.starts_with("Root: seed-\\u{754c}-\\x1b\\x07\\n\n"));
        assert!(
            text.lines()
                .any(|line| line == format!("Coverage: {label}"))
        );
        assert!(
            text.lines()
                .any(|line| line == "Snapshot time: 2027-01-15T08:00:00.125Z")
        );
        assert!(text.bytes().all(|byte| matches!(byte, b'\n' | b' '..=b'~')));
    }
    times.reference_at = UNIX_EPOCH - Duration::from_millis(125);
    assert_eq!(times.format_reference_utc(), "1969-12-31T23:59:59.875Z");
}

#[test]
fn plain_output_distinguishes_empty_unknown_and_tiny_maps() {
    let seed = seed::snapshot(Path::new("seed"));
    let with_bytes = |name: &str, value| {
        let mut root = seed.root().clone();
        root.path = name.into();
        root.subtree_bytes = ByteSizes {
            apparent: value,
            allocated: value,
        };
        root.descendants = Counts::default();
        root.coverage = if value == Bytes::Unknown {
            Coverage::Unobserved
        } else {
            Coverage::Complete
        };
        Snapshot::new(
            root.id,
            [root],
            seed.times(),
            seed.attribution(),
            Vec::new(),
        )
        .unwrap()
    };
    let empty = ascii_render(&with_bytes("empty", Bytes::Known(0)), clip(40, 12));
    assert!(empty.starts_with("Root: empty\nAllocated: 0 B\nApparent: 0 B\nCoverage: complete\n"));
    assert!(empty.contains(
        "Map summary: no bytes to draw for the selected metric\nDescendants: 0 files, 0 directories"
    ));
    let unknown = ascii_render(&with_bytes("unknown", Bytes::Unknown), clip(40, 12));
    assert!(unknown.starts_with(
        "Root: unknown\nAllocated: unknown\nApparent: unknown\nCoverage: unobserved\n"
    ));
    assert!(unknown.contains("Map summary: no measurements for the selected metric"));
    let partial = ascii_render(&with_bytes("partial", Bytes::Partial(0)), clip(40, 12));
    assert!(partial.contains("Map summary: no positive measured bytes in the partial total"));
    let tiny = ascii_render(&seed, clip(3, 2));
    assert!(
        tiny.starts_with("Root: seed\nAllocated: 80+ B\nApparent: 156+ B\nCoverage: partial\n")
    );
    assert!(tiny.contains(
        "Map summary: map viewport is too small for tiles\nDescendants: 6 files, 1 directory"
    ));
    for (columns, rows) in [(0, 12), (20, 0)] {
        assert!(
            ascii_render(&seed, clip(columns, rows)).contains("Map summary: map viewport is empty")
        );
    }
    assert!(!ascii_render(&seed, clip(4, 2)).contains("Map summary:"));
}

fn adjacent_seed() -> Snapshot {
    let seed = seed::snapshot(Path::new("adjacent"));
    let sizes = |value| ByteSizes {
        apparent: Bytes::Known(value),
        allocated: Bytes::Known(value),
    };
    let mut root = seed.root().clone();
    root.subtree_bytes = sizes(100);
    root.coverage = Coverage::Complete;
    root.descendants = Counts {
        files: 2,
        directories: 0,
    };
    let children =
        [(seed::RECENT, "alpha", 51), (seed::OLD, "beta", 49)].map(|(id, name, weight)| {
            let mut entry = seed.entry(id).unwrap().clone();
            entry.parent = Some(root.id);
            entry.path = root.path.join(name);
            entry.modified_at = Some(seed.times().reference_at);
            entry.observed_bytes = sizes(weight);
            entry.subtree_bytes = sizes(weight);
            entry
        });
    Snapshot::new(
        root.id,
        [root].into_iter().chain(children),
        seed.times(),
        seed.attribution(),
        Vec::new(),
    )
    .unwrap()
}

#[test]
fn shared_edges_and_grouping_hold_around_the_footprint_at_both_aspects() {
    let snapshot = adjacent_seed();
    for ratio in [1, 2] {
        let metrics = TerminalMetrics::from_viewport(40, 20, Some((400, 200 * ratio)));
        for (columns, rows) in [(8, 2), (9, 2), (9, 5)] {
            let layout = terminal_map(&snapshot, columns, rows, metrics);
            let frame = TerminalFrame::quantize(
                &layout,
                metrics,
                TerminalViewport::new(clip(columns, rows)),
            );
            let tiles = &layout.tiles[1..];
            assert_eq!(tiles.len(), 2);
            assert_eq!(tiles[1].id, TileId::Entry(seed::OLD));
            let area =
                |rectangle: LayoutRect| rectangle.width() * rectangle.height() / f64::from(ratio);
            assert_eq!(
                area(tiles[0].rect) + area(tiles[1].rect),
                f64::from(columns * rows)
            );
            let cells = &frame.tiles()[1..];
            if ratio == 2 && rows == 5 {
                assert_eq!(cells[0].rect.bottom, cells[1].rect.top);
            } else {
                assert_eq!(cells[0].rect.right, cells[1].rect.left);
            }
            let mut occupied = 0;
            for (tile, cell) in tiles.iter().zip(cells) {
                assert_eq!(tile.id, cell.id);
                let rect = cell.rect;
                let snapped = rect.width() * rect.height();
                occupied += snapped;
                let continuous = area(tile.rect);
                let bound = tile.rect.width() + tile.rect.height() / f64::from(ratio) + 1.0;
                assert!((f64::from(snapped) - continuous).abs() <= bound);
                for row in rect.top..rect.bottom {
                    for column in rect.left..rect.right {
                        assert_eq!(frame.hit_test(column, row), Some(tile.id));
                    }
                }
            }
            assert_eq!(occupied, columns * rows);
        }
    }
}

#[test]
fn same_age_neighbors_keep_their_labels_boundaries_and_pick_ids() {
    let snapshot = adjacent_seed();
    for ratio in [1, 2] {
        let metrics = TerminalMetrics::from_viewport(28, 4, Some((280, 40 * ratio)));
        let layout = terminal_map(&snapshot, 28, 4, metrics);
        assert!(
            layout
                .tiles
                .iter()
                .all(|tile| tile.age.band == AgeBand::Recent)
        );
        for origin_column in [0.0, -1.0] {
            let viewport = TerminalViewport {
                origin_column,
                ..TerminalViewport::new(clip(28, 4))
            };
            let frame = TerminalFrame::quantize(&layout, metrics, viewport);
            let split = 14 - u16::from(origin_column < 0.0);
            for (glyphs, border, corner, fill) in [
                (Glyphs::Ascii, "|", "+", "#"),
                (Glyphs::Utf8, "│", "┌", "▓"),
            ] {
                let painted =
                    TerminalText { glyphs }.paint(&snapshot, &layout, &frame, viewport.clip);
                let label: String = painted[1].iter().map(|cell| cell.symbol.as_ref()).collect();
                assert!(label.contains(&format!("beta 49 B {fill}")));
                if origin_column == 0.0 {
                    assert!(label.contains(&format!("alpha 51 B {fill}{border}{border}")));
                } else {
                    assert!(label.contains(&format!("alpha 51 B {border}{border}")));
                }
                assert_eq!(painted[0][usize::from(split)].symbol, corner);
                assert_eq!(painted[2][usize::from(split - 1)].symbol, border);
                assert_eq!(painted[2][usize::from(split)].symbol, border);
                assert_eq!(painted[2][usize::from(split - 2)].symbol, fill);
                assert_eq!(painted[2][usize::from(split + 1)].symbol, fill);
                assert_eq!(
                    frame.hit_test(split - 1, 2),
                    Some(TileId::Entry(seed::RECENT))
                );
                assert_eq!(frame.hit_test(split, 2), Some(TileId::Entry(seed::OLD)));
                for (row, cells) in painted.iter().enumerate() {
                    for (column, cell) in cells.iter().enumerate() {
                        assert_eq!(cell.tile, frame.hit_test(column as u16, row as u16));
                    }
                }
            }
        }
    }
}

#[test]
fn seed_layout_uses_attributed_area_and_keeps_both_byte_figures() {
    let snapshot = seed::snapshot(Path::new("seed"));
    let metrics = TerminalMetrics::default();
    let layout = terminal_map(&snapshot, 80, 24, metrics);
    assert_eq!(layout, terminal_map(&snapshot, 80, 24, metrics));
    let docs = layout
        .tiles
        .iter()
        .find(|tile| tile.id == TileId::Entry(seed::DOCS))
        .unwrap();
    let old = layout
        .tiles
        .iter()
        .find(|tile| tile.id == TileId::Entry(seed::OLD))
        .unwrap();
    let recent = layout
        .tiles
        .iter()
        .find(|tile| tile.id == TileId::Entry(seed::RECENT))
        .unwrap();
    let area = |rect: LayoutRect| rect.width() * rect.height();
    assert_eq!(area(docs.rect), area(layout.bounds) * 48.0 / 80.0);
    assert_eq!(area(old.rect), area(docs.rect) * 40.0 / 48.0);
    assert_eq!(area(recent.rect), area(docs.rect) * 8.0 / 48.0);
    assert_eq!(recent.style, StyleRole::SiblingGroup(seed::DOCS));
    assert_eq!(docs.age.band, AgeBand::Recent);
    assert_eq!(docs.age.timestamp, Some(seed::reference_time()));
    assert_eq!(
        seed::days_ago(2),
        docs.details(&snapshot)
            .unwrap()
            .entry
            .unwrap()
            .modified_at
            .unwrap()
    );
    assert_eq!(
        TileDetails::for_entry(&snapshot, seed::ALIAS)
            .unwrap()
            .attributed
            .allocated,
        Bytes::Known(0)
    );
    assert_eq!(
        TileDetails::for_entry(&snapshot, seed::UNKNOWN)
            .unwrap()
            .attributed
            .allocated,
        Bytes::Unknown
    );
    assert_eq!(
        layout
            .entries_without_bytes(&snapshot)
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [seed::UNKNOWN]
    );
    assert!(
        layout
            .tiles
            .iter()
            .all(|tile| !matches!(tile.id, TileId::Entry(seed::ALIAS | seed::UNKNOWN)))
    );

    let explicit = Treemap::default()
        .layout(
            &snapshot,
            LayoutRequest {
                root: seed::ROOT,
                metric: ByteMetric::Apparent,
                bounds: layout.bounds,
            },
        )
        .unwrap();
    assert_eq!(explicit.metric, ByteMetric::Apparent);
    assert!(
        explicit
            .tiles
            .iter()
            .any(|tile| tile.id == TileId::Entry(seed::UNKNOWN) && tile.weight == Bytes::Known(12))
    );

    let fallback = Treemap::default()
        .layout(
            &snapshot,
            LayoutRequest {
                root: seed::UNKNOWN,
                metric: ByteMetric::Allocated,
                bounds: layout.bounds,
            },
        )
        .unwrap();
    assert_eq!(fallback.metric, ByteMetric::Apparent);
    assert_eq!(fallback.tiles[0].weight, Bytes::Known(12));
    assert!(
        TerminalText {
            glyphs: Glyphs::Ascii
        }
        .legend(ByteMetric::Allocated, fallback.metric)
        .contains("apparent bytes (allocated unavailable)")
    );
}

#[test]
fn directory_overhead_keeps_its_own_area_and_zoom_reveals_group_members() {
    let snapshot = seed::snapshot(Path::new("seed"));
    let entries = snapshot.entries().cloned().map(|mut entry| {
        if entry.id == seed::ROOT {
            entry.subtree_bytes.allocated = Bytes::Partial(100);
            entry.observed_bytes.allocated = Bytes::Known(20);
        }
        entry
    });
    let snapshot = Snapshot::new(
        seed::ROOT,
        entries,
        snapshot.times(),
        snapshot.attribution(),
        snapshot.issues().to_vec(),
    )
    .unwrap();
    let metrics = TerminalMetrics::default();
    let overview = terminal_map(&snapshot, 16, 6, metrics);
    let group = overview
        .tiles
        .iter()
        .find(|tile| matches!(tile.id, TileId::Group(id) if id.parent == seed::ROOT))
        .unwrap();
    assert!(group.members.contains(&seed::TINY));
    assert!(group.members.contains(&seed::ALIAS));
    assert!(group.members.contains(&seed::UNKNOWN));
    let details = group.details(&snapshot).unwrap();
    assert_eq!(details.attributed.allocated, group.weight);
    assert!(matches!(group.weight, Bytes::Partial(_)));
    assert_eq!(details.age.age.coverage, Coverage::Partial);
    assert!(details.age.missing_timestamp && details.age.incomplete_scan);

    let zoomed = terminal_map(&snapshot, 100, 40, metrics);
    let frame = TerminalFrame::quantize(&zoomed, metrics, TerminalViewport::new(clip(100, 40)));
    let mut overhead = 0;
    for row in 0..40 {
        for column in 0..100 {
            if frame.hit_test(column, row) == Some(TileId::Entry(seed::ROOT)) {
                overhead += 1;
            }
        }
    }
    assert_eq!(overhead, 814);
    assert!(i32::abs(overhead - 800) <= 100 + 40 + 1);
    assert!(
        frame
            .tiles()
            .iter()
            .any(|tile| tile.id == TileId::Entry(seed::TINY))
    );
}

#[test]
fn metrics_pan_and_paint_pick_share_the_exact_clipped_cells() {
    let snapshot = seed::snapshot(Path::new("seed"));
    let fallback = TerminalMetrics::default();
    let square = TerminalMetrics::from_viewport(80, 24, Some((800, 240)));
    let tall = TerminalMetrics::from_viewport(80, 24, Some((800, 480)));
    assert_eq!(tall, fallback);
    for pixels in [None, Some((0, 480)), Some((80, 480)), Some((4, 240))] {
        assert_eq!(TerminalMetrics::from_viewport(80, 24, pixels), fallback);
    }
    assert_eq!(
        fallback.bounds(20, 10).width(),
        fallback.bounds(20, 10).height()
    );
    assert_eq!(square.bounds(20, 10).height(), 10.0);
    let square_layout = terminal_map(&snapshot, 40, 24, square);
    let tall_layout = terminal_map(&snapshot, 40, 24, tall);
    assert_ne!(
        square_layout.tiles[1].rect.width(),
        tall_layout.tiles[1].rect.width()
    );
    let viewport = TerminalViewport {
        clip: CellRect {
            left: 2,
            top: 3,
            right: 38,
            bottom: 19,
        },
        origin_column: -5.5,
        origin_row: 6.0,
    };
    let frame = TerminalFrame::quantize(&tall_layout, tall, viewport);
    assert_eq!(frame.hit_test(2, 5), None);
    assert_eq!(frame.hit_test(2, 6), Some(TileId::Entry(seed::OLD)));
    assert_eq!(frame.hit_test(38, 6), None);
    for glyphs in [Glyphs::Ascii, Glyphs::Utf8] {
        let text = TerminalText { glyphs };
        let painted = text.paint(&snapshot, &tall_layout, &frame, viewport.clip);
        for (row, cells) in painted.iter().enumerate() {
            let line: String = cells.iter().map(|cell| cell.symbol.as_ref()).collect();
            assert_eq!(line.width(), usize::from(viewport.clip.width()));
            for (column, cell) in cells.iter().enumerate() {
                assert_eq!(
                    cell.tile,
                    frame.hit_test(
                        viewport.clip.left + column as u16,
                        viewport.clip.top + row as u16
                    ),
                );
            }
        }
        let rendered = text.render(
            &snapshot,
            &tall_layout,
            &frame,
            viewport.clip,
            ByteMetric::Allocated,
        );
        assert!(rendered.contains("Allocated: 80+ B"));
        assert!(rendered.contains("Apparent: 156+ B"));
        assert!(rendered.contains("Unknown allocated bytes: 1 entry"));
        assert!(rendered.contains(&format!("{} <1d", glyphs.age(AgeBand::Recent))));
        assert_eq!(rendered.is_ascii(), glyphs == Glyphs::Ascii);
        assert!(!rendered.contains('\x1b'));
    }
}

fn crowded() -> Snapshot {
    let snapshot = seed::snapshot(Path::new("crowded"));
    let mut entries = snapshot.entries().cloned().collect::<Vec<_>>();
    entries[0].coverage = Coverage::Complete;
    entries.truncate(5);
    let file = entries[2].clone();
    let directory = entries[1].clone();
    for (index, weight) in [48_000, 24_000, 12_000].into_iter().enumerate() {
        let dir_id = EntryId(10 + index as u64);
        let mut dir = directory.clone();
        dir.id = dir_id;
        dir.path = snapshot.root().path.join(format!("dominant-{index}"));
        dir.descendants = Counts {
            files: 1,
            directories: 0,
        };
        dir.subtree_bytes = ByteSizes {
            apparent: Bytes::Known(weight * 2),
            allocated: Bytes::Known(weight),
        };
        let mut child = file.clone();
        child.parent = Some(dir_id);
        child.id = EntryId(20 + index as u64);
        child.path = dir.path.join("payload");
        child.subtree_bytes = dir.subtree_bytes;
        child.observed_bytes = dir.subtree_bytes;
        entries.extend([dir, child]);
    }
    for index in 0..2_000 {
        let mut child = file.clone();
        child.parent = Some(seed::ROOT);
        child.id = EntryId(100 + index);
        child.path = snapshot.root().path.join(format!("tiny-{index:04}"));
        child.subtree_bytes = ByteSizes {
            apparent: Bytes::Known(4),
            allocated: Bytes::Known(4),
        };
        child.observed_bytes = child.subtree_bytes;
        entries.push(child);
    }
    entries[0].subtree_bytes = ByteSizes {
        apparent: Bytes::Known(176_136),
        allocated: Bytes::Known(92_072),
    };
    entries[0].descendants = Counts {
        files: 2_006,
        directories: 4,
    };
    Snapshot::new(
        seed::ROOT,
        entries,
        snapshot.times(),
        snapshot.attribution(),
        Vec::new(),
    )
    .unwrap()
}

#[test]
fn crowded_siblings_preserve_totals_and_contiguous_targets_at_three_sizes() {
    let snapshot = crowded();
    let metrics = TerminalMetrics::default();
    for (width, height) in [(120, 40), (80, 24), (40, 12)] {
        let layout = terminal_map(&snapshot, width, height, metrics);
        let frame =
            TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip(width, height)));
        let group = layout
            .tiles
            .iter()
            .find(|tile| matches!(tile.id, TileId::Group(id) if id.parent == seed::ROOT))
            .unwrap();
        assert_eq!(group.members.len(), 2_002);
        assert_eq!(&group.members[..2], &[seed::DOCS, seed::ARCHIVE]);
        let details = group.details(&snapshot).unwrap();
        assert_eq!(
            details.attributed,
            ByteSizes {
                apparent: Bytes::Known(8_136),
                allocated: Bytes::Known(8_072)
            }
        );
        assert_eq!(
            details.counts,
            Counts {
                files: 2_003,
                directories: 1
            }
        );
        let sibling_tiles = &layout.tiles[1..];
        assert_eq!(
            sibling_tiles
                .iter()
                .map(|tile| match tile.weight {
                    Bytes::Known(value) => value,
                    _ => panic!("crowded fixture has complete sizes"),
                })
                .sum::<u64>(),
            92_072
        );
        for tile in sibling_tiles {
            let cells = frame
                .tiles()
                .iter()
                .find(|cell| cell.id == tile.id)
                .unwrap()
                .rect;
            let expected = tile.rect.width() * tile.rect.height() / 2.0;
            let actual = f64::from(cells.width()) * f64::from(cells.height());
            assert!(
                (actual - expected).abs() <= tile.rect.width() + tile.rect.height() / 2.0 + 1.0
            );
            for row in cells.top..cells.bottom {
                for column in cells.left..cells.right {
                    assert_eq!(frame.hit_test(column, row), Some(tile.id));
                }
            }
        }
    }
    let summary = terminal_map(&snapshot, 1, 1, metrics);
    let frame = TerminalFrame::quantize(&summary, metrics, TerminalViewport::new(clip(1, 1)));
    assert_eq!(frame.hit_test(0, 0), Some(TileId::Entry(seed::ROOT)));
    assert!(
        TerminalText {
            glyphs: Glyphs::Ascii
        }
        .render(
            &snapshot,
            &summary,
            &frame,
            clip(1, 1),
            ByteMetric::Allocated
        )
        .starts_with("Root: crowded\nAllocated: 89.9 KiB")
    );
    let empty = terminal_map(&snapshot, 0, 10, metrics);
    assert!(empty.tiles.is_empty());
}

#[test]
fn age_boundaries_missing_future_and_recomputed_directory_maximum() {
    let snapshot = seed::snapshot(Path::new("seed"));
    let reference = snapshot.times().reference_at;
    let update = |elapsed: Option<Duration>| {
        let entries = snapshot.entries().cloned().map(|mut entry| {
            if entry.id == seed::RECENT {
                entry.modified_at = elapsed
                    .map(|age| reference - age)
                    .or(Some(reference + Duration::from_secs(1)));
            }
            entry
        });
        Snapshot::new(
            seed::ROOT,
            entries,
            snapshot.times(),
            snapshot.attribution(),
            snapshot.issues().to_vec(),
        )
        .unwrap()
    };
    for (age, band) in [
        (
            Duration::from_secs(86_400) - Duration::from_nanos(100),
            AgeBand::Recent,
        ),
        (Duration::from_secs(86_400), AgeBand::Middle),
        (Duration::from_secs(30 * 86_400), AgeBand::Middle),
        (
            Duration::from_secs(30 * 86_400) + Duration::from_nanos(100),
            AgeBand::Old,
        ),
    ] {
        assert_eq!(
            TileDetails::for_entry(&update(Some(age)), seed::DOCS)
                .unwrap()
                .age
                .age
                .band,
            band
        );
    }
    let updated = update(None);
    let future = TileDetails::for_entry(&updated, seed::RECENT).unwrap().age;
    assert_eq!(future.age.band, AgeBand::Unknown);
    assert!(future.future_timestamp);
    assert!(!future.missing_timestamp);
    let missing = TileDetails::for_entry(&updated, seed::UNKNOWN).unwrap().age;
    assert_eq!(missing.age.band, AgeBand::Unknown);
    assert_eq!(missing.age.coverage, Coverage::Unobserved);
    assert!(missing.missing_timestamp && !missing.future_timestamp);
    let docs = TileDetails::for_entry(&updated, seed::DOCS).unwrap().age;
    assert_eq!(docs.age.timestamp, Some(seed::days_ago(45)));
    assert_eq!(docs.age.coverage, Coverage::Partial);
    assert!(docs.future_timestamp);
    let root = TileDetails::for_entry(&updated, seed::ROOT).unwrap().age;
    assert!(root.missing_timestamp && root.incomplete_scan);
}

#[test]
fn grapheme_labels_fit_and_native_controls_are_escaped() {
    let name = OsStr::new("e\u{301}界\u{1b}\n\u{202e}\\");
    assert_eq!(
        escape_label(name, Glyphs::Utf8),
        "e\u{301}界\\x1b\\n\\u{202e}\\\\"
    );
    assert_eq!(
        escape_label(name, Glyphs::Ascii),
        "e\\u{301}\\u{754c}\\x1b\\n\\u{202e}\\\\"
    );
    let original = seed::snapshot(Path::new("seed"));
    let mut entry = original.entry(seed::RECENT).unwrap().clone();
    entry.path = "e\u{301}界abcd".into();
    entry.parent = None;
    let snapshot = Snapshot::new(
        entry.id,
        [entry],
        original.times(),
        original.attribution(),
        Vec::new(),
    )
    .unwrap();
    let metrics = TerminalMetrics::default();
    for (width, expected) in [
        (4, "|e\u{301}…|"),
        (5, "|e\u{301}… |"),
        (6, "|e\u{301}界…|"),
        (16, "|e\u{301}界abcd 8 B ▓ |"),
    ] {
        let layout = terminal_map(&snapshot, width, 3, metrics);
        let clip = clip(width, 3);
        let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
        let painted = TerminalText {
            glyphs: Glyphs::Utf8,
        }
        .paint(&snapshot, &layout, &frame, clip);
        let line: String = painted[1].iter().map(|cell| cell.symbol.as_ref()).collect();
        let expected = expected.replace('|', "│");
        assert_eq!(line.width(), usize::from(width));
        assert_eq!(line, expected);
    }
}

#[cfg(unix)]
#[test]
fn invalid_utf8_preserves_each_filename_byte() {
    use std::os::unix::ffi::OsStrExt;
    let name = OsStr::from_bytes(b"bad-\xc3\x28\xff");
    for glyphs in [Glyphs::Ascii, Glyphs::Utf8] {
        assert_eq!(escape_label(name, glyphs), "bad-\\xc3(\\xff");
    }
}

#[test]
fn single_remainder_keeps_its_entry_identity() {
    let snapshot = adjacent_seed();
    for (width, height) in [(8, 2), (9, 2), (80, 24)] {
        let layout = terminal_map(&snapshot, width, height, TerminalMetrics::default());
        assert!(
            layout
                .tiles
                .iter()
                .any(|tile| tile.id == TileId::Entry(seed::OLD))
        );
        assert!(
            !layout
                .tiles
                .iter()
                .any(|tile| matches!(tile.id, TileId::Group(_)))
        );
    }
}

#[test]
fn deterministic_fuzz_renders_thousands_of_weighted_maps() {
    let base = adjacent_seed();
    let mut random = 0x71b9_4a2du64;
    for case in 0..3000 {
        let mut next = || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };
        let count = 2 + (next() % 30) as usize;
        let mut entries = Vec::new();
        let mut sum = 0;
        for i in 0..count {
            let mut file = base.entry(seed::RECENT).unwrap().clone();
            let weight = 1 + next() % 10_000;
            sum += weight;
            file.id = EntryId(1000 + i as u64);
            file.path = base.root().path.join(format!("file-{i}"));
            file.subtree_bytes = ByteSizes {
                apparent: Bytes::Known(weight),
                allocated: Bytes::Known(weight),
            };
            file.observed_bytes = file.subtree_bytes;
            entries.push(file);
        }
        let mut root = base.root().clone();
        root.subtree_bytes = ByteSizes {
            apparent: Bytes::Known(sum),
            allocated: Bytes::Known(sum),
        };
        root.descendants = Counts {
            files: count as u64,
            directories: 0,
        };
        entries.insert(0, root);
        let snapshot = Snapshot::new(
            base.root().id,
            entries,
            base.times(),
            base.attribution(),
            Vec::new(),
        )
        .unwrap();
        let width = 4 + (next() % 117) as u16;
        let height = 2 + (next() % 39) as u16;
        let metrics = TerminalMetrics::from_cell_aspect(if case % 2 == 0 { 1.0 } else { 2.0 });
        let layout = terminal_map(&snapshot, width, height, metrics);
        let frame =
            TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip(width, height)));
        let text = TerminalText {
            glyphs: if case % 2 == 0 {
                Glyphs::Ascii
            } else {
                Glyphs::Utf8
            },
        };
        let rendered = text.render(
            &snapshot,
            &layout,
            &frame,
            clip(width, height),
            ByteMetric::Allocated,
        );
        assert!(!rendered.is_empty(), "case {case}");
        let accounted: u64 = layout
            .tiles
            .iter()
            .skip(1)
            .map(|tile| match tile.weight {
                Bytes::Known(n) => n,
                _ => panic!("case {case}"),
            })
            .sum();
        assert_eq!(accounted, sum, "case {case}");
    }
}

#[test]
fn dominant_remainders_keep_nested_directory_named_and_openable() {
    let base = seed::snapshot(Path::new("root"));
    for small_count in [100u64, 200] {
        let total = 100 + small_count * 30;
        let sizes = ByteSizes {
            apparent: Bytes::Known(total),
            allocated: Bytes::Known(total),
        };
        let mut root = base.root().clone();
        root.subtree_bytes = sizes;
        let mut directory = base.entry(seed::DOCS).unwrap().clone();
        directory.subtree_bytes = sizes;
        directory.descendants = Counts {
            files: small_count + 1,
            directories: 0,
        };
        root.descendants = Counts {
            files: small_count + 1,
            directories: 1,
        };
        let mut entries = vec![root, directory.clone()];
        for i in 0..=small_count {
            let mut entry = base.entry(seed::RECENT).unwrap().clone();
            entry.id = EntryId(1000 + i);
            entry.path = directory.path.join(format!("file-{i}"));
            let weight = if i == 0 { 100 } else { 30 };
            entry.subtree_bytes = ByteSizes {
                apparent: Bytes::Known(weight),
                allocated: Bytes::Known(weight),
            };
            entry.observed_bytes = entry.subtree_bytes;
            entries.push(entry);
        }
        let snapshot = Snapshot::new(
            seed::ROOT,
            entries,
            base.times(),
            base.attribution(),
            Vec::new(),
        )
        .unwrap();
        let metrics = TerminalMetrics::default();
        let layout = terminal_map(&snapshot, 40, 12, metrics);
        assert!(
            layout
                .tiles
                .iter()
                .any(|tile| tile.id == TileId::Entry(seed::DOCS))
        );
        assert!(
            !layout
                .tiles
                .iter()
                .any(|tile| matches!(tile.id, TileId::Group(group) if group.parent == seed::DOCS))
        );
        let opened = metrics
            .treemap()
            .layout(
                &snapshot,
                LayoutRequest {
                    root: seed::DOCS,
                    metric: ByteMetric::Allocated,
                    bounds: metrics.bounds(40, 12),
                },
            )
            .unwrap();
        let group = opened
            .tiles
            .iter()
            .find(|tile| matches!(tile.id, TileId::Group(_)))
            .unwrap();
        assert!(group.members.len() > 1);
        let frame = TerminalFrame::quantize(&opened, metrics, TerminalViewport::new(clip(40, 12)));
        let rendered = TerminalText {
            glyphs: Glyphs::Ascii,
        }
        .render(
            &snapshot,
            &opened,
            &frame,
            clip(40, 12),
            ByteMetric::Allocated,
        );
        assert!(rendered.contains("Other items ("), "{rendered}");
    }
}

#[test]
fn map_header_formats_iec_bytes_and_preserves_incomplete_values() {
    let base = seed::snapshot(Path::new("units"));
    for (allocated, apparent, expected_allocated, expected_apparent) in [
        (
            Bytes::Known(1024),
            Bytes::Known(1_048_576),
            "1.0 KiB",
            "1.0 MiB",
        ),
        (
            Bytes::Known(1_073_741_824),
            Bytes::Partial(1_099_511_627_776),
            "1.0 GiB",
            "1.0+ TiB",
        ),
        (Bytes::Unknown, Bytes::Partial(0), "unknown", "0+ B"),
    ] {
        let mut root = base.root().clone();
        root.subtree_bytes = ByteSizes {
            allocated,
            apparent,
        };
        let snapshot = Snapshot::new(
            root.id,
            [root],
            base.times(),
            base.attribution(),
            Vec::new(),
        )
        .unwrap();
        let rendered = ascii_render(&snapshot, clip(40, 12));
        assert!(
            rendered.contains(&format!("Allocated: {expected_allocated}\n")),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("Apparent: {expected_apparent}\n")),
            "{rendered}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_map_heading_formats_verbatim_paths_and_preserves_safe_names() {
    for (path, expected) in [
        (r"\\?\C:\Program Files\Example", r"C:\Program Files\Example"),
        (r"\\?\UNC\server\share\folder", r"\\server\share\folder"),
        (r"C:\Program Files\Example", r"C:\Program Files\Example"),
        ("C:\\temp\\bad\u{1b}name", r"C:\temp\bad\x1bname"),
    ] {
        let snapshot = seed::snapshot(Path::new(path));
        let rendered = ascii_render(&snapshot, clip(80, 24));
        assert_eq!(
            rendered.lines().next(),
            Some(format!("Root: {expected}").as_str())
        );
    }
}
