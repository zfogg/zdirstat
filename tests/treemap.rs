#[path = "support/snapshot.rs"]
mod seed;

use std::{ffi::OsStr, path::Path, time::Duration};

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
    assert_eq!(docs.age.modified_at, Some(seed::reference_time()));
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
        .starts_with("crowded\nAllocated: 92072 B")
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
    let docs = TileDetails::for_entry(&updated, seed::DOCS).unwrap().age;
    assert_eq!(docs.age.modified_at, Some(seed::days_ago(45)));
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
        (4, "|e\u{301}~|"),
        (5, "|e\u{301}~ |"),
        (6, "|e\u{301}界~|"),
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
