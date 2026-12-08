//! Compile through a root integration test once the adapter modules are available.
#![allow(dead_code)] // The shared fixture modules are also used by foundation-only tests.

#[path = "../support/disposable_tree.rs"]
mod disposable_tree;
mod navigation;
mod png;
#[path = "../support/scenarios.rs"]
mod scenarios;
#[path = "../support/snapshot.rs"]
mod snapshot;

use std::{collections::HashSet, ffi::OsStr, path::Path, time::SystemTime};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zdirstat::{
    map::{
        AgeBand, CellRect, Glyphs, Layout, LayoutRequest, MapLayout, StyleRole, TerminalCell,
        TerminalFrame, TerminalMetrics, TerminalText, TerminalViewport, TileDetails, TileId,
        Treemap,
    },
    palette::{ColorChoice, ColorDepth, TerminalPalette, Theme},
    scan::NativeSnapshotProvider,
    snapshot::{ByteMetric, Bytes, Coverage, EntryId, EntryKind, LocalSnapshotProvider, Snapshot},
};

use disposable_tree::{DisposableTree, SPARSE_BYTES, WIDE_NAME};
use scenarios::{AGE_CASES, MixedRevision, SMALL_SPLIT, STANDARD, TOO_SMALL, WIDE};

fn mixed(revision: MixedRevision) -> Snapshot {
    scenarios::mixed_snapshot(Path::new("mixed-fixture"), revision)
}

fn apportion(bytes: Bytes) -> u64 {
    match bytes {
        Bytes::Known(bytes) | Bytes::Partial(bytes) => bytes,
        Bytes::Unknown => 0,
    }
}

fn area(rect: zdirstat::map::LayoutRect) -> f64 {
    (rect.right - rect.left) * (rect.bottom - rect.top)
}

fn terminal_view(
    snapshot: &Snapshot,
    root: EntryId,
    metric: ByteMetric,
    size: (u16, u16),
    pixels: Option<(u16, u16)>,
) -> (Layout, TerminalFrame, CellRect) {
    let (width, height) = size;
    let metrics = TerminalMetrics::from_viewport(width, height, pixels);
    let clip = CellRect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    let layout = metrics
        .treemap()
        .layout(
            snapshot,
            LayoutRequest {
                root,
                metric,
                bounds: metrics.bounds(width, height),
            },
        )
        .unwrap();
    let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
    (layout, frame, clip)
}

fn checked_paint(
    text: TerminalText,
    snapshot: &Snapshot,
    layout: &Layout,
    frame: &TerminalFrame,
    clip: CellRect,
) -> Vec<Vec<TerminalCell>> {
    let rows = text.paint(snapshot, layout, frame, clip);
    assert_eq!(rows.len(), usize::from(clip.height()));
    for (y, row) in (clip.top..clip.bottom).zip(&rows) {
        assert_eq!(row.len(), usize::from(clip.width()));
        for (x, cell) in (clip.left..clip.right).zip(row) {
            assert_eq!(cell.tile, frame.hit_test(x, y), "paint/pick at ({x}, {y})");
        }
    }
    rows
}

#[test]
fn native_tree_records_sparse_allocation_and_object_attribution() {
    let fixture = DisposableTree::new().unwrap();
    let start = SystemTime::now();
    let scan = NativeSnapshotProvider.open(&fixture.root()).unwrap();
    let times = scan.times();
    assert!(start <= times.started_at && times.started_at <= times.reference_at);
    assert!(times.reference_at <= times.finished_at && times.finished_at <= SystemTime::now());
    let file = |name: &str| {
        scan.entries()
            .find(|entry| entry.path.file_name() == Some(OsStr::new(name)))
            .unwrap()
    };
    let sparse = file("sparse.dat");
    assert_eq!(sparse.observed_bytes.apparent, Bytes::Known(SPARSE_BYTES));
    eprintln!(
        "sparse={} logical={SPARSE_BYTES} allocated={:?}",
        fixture.sparse, sparse.observed_bytes.allocated
    );
    if fixture.sparse {
        assert!(matches!(sparse.observed_bytes.allocated, Bytes::Known(n) if n < SPARSE_BYTES));
    }
    assert_eq!(
        file(WIDE_NAME).modified_at,
        Some(snapshot::reference_time() - std::time::Duration::from_secs(60))
    );
    let file_total: u64 = scan
        .entries()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| apportion(e.subtree_bytes.apparent))
        .sum();
    if fixture.hard_link {
        assert!(file("old.dat").object.is_some());
        assert_eq!(file("old.dat").object, file("old-link.dat").object);
    }
    assert_eq!(file_total, fixture.expected_file_bytes());
    let empty = NativeSnapshotProvider.open(&fixture.empty_root()).unwrap();
    assert_eq!(empty.entries().len(), 1);
    assert_eq!(empty.root().coverage, Coverage::Complete);
}

#[test]
fn production_ages_and_area_follow_the_shared_snapshot() {
    let seed = mixed(MixedRevision::Initial);
    let revised = mixed(MixedRevision::NewestRemoved);
    for (id, band, coverage) in AGE_CASES {
        let details = TileDetails::for_entry(&seed, id).unwrap();
        assert_eq!(
            (details.age.age.band, details.age.age.coverage),
            (band, coverage),
            "{id:?}"
        );
    }
    let age = |seed: &Snapshot| TileDetails::for_entry(seed, scenarios::MIXED).unwrap().age;
    assert_eq!(
        age(&seed).age.modified_at,
        seed.entry(scenarios::NEWEST).unwrap().modified_at
    );
    assert_eq!(age(&revised).age.modified_at, Some(snapshot::days_ago(45)));
    assert_eq!(age(&revised).age.band, AgeBand::Old);
    assert!(age(&revised).incomplete_scan);
    let missing = TileDetails::for_entry(&seed, scenarios::MISSING_TIME).unwrap();
    assert!(missing.age.missing_timestamp && !missing.entry.unwrap().stale);
    assert!(
        TileDetails::for_entry(&seed, scenarios::FUTURE)
            .unwrap()
            .age
            .future_timestamp
    );

    for (metric, total, sparse_larger) in [
        (ByteMetric::Apparent, 8_392_785, true),
        (ByteMetric::Allocated, 36_864, false),
    ] {
        // Allow the apparent-byte map to expose even the tiny subtree next to
        // the 8 MiB sparse file, independently of terminal grouping thresholds.
        let layout = Treemap::with_minimum_footprint(1, 1)
            .layout(
                &seed,
                LayoutRequest {
                    root: scenarios::ROOT,
                    metric,
                    bounds: zdirstat::map::LayoutRect {
                        left: 0.0,
                        top: 0.0,
                        right: 100_000.0,
                        bottom: 100_000.0,
                    },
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
        assert_eq!(layout.metric, metric);
        assert_eq!(tile(scenarios::ROOT).weight, Bytes::Partial(total));
        assert_eq!(
            area(tile(scenarios::SPARSE).rect) > area(tile(scenarios::OLD).rect),
            sparse_larger
        );
    }
}

#[test]
fn ascii_plain_has_boundaries_between_same_age_neighbors() {
    let seed = mixed(MixedRevision::Initial);
    let (layout, frame, clip) = terminal_view(
        &seed,
        scenarios::ROOT,
        ByteMetric::Allocated,
        STANDARD,
        None,
    );
    let text = TerminalText {
        glyphs: Glyphs::Ascii,
    };
    let rendered = text.render(&seed, &layout, &frame, clip, ByteMetric::Allocated);
    let painted = checked_paint(text, &seed, &layout, &frame, clip);
    assert!(
        rendered
            .bytes()
            .all(|byte| byte == b'\n' || (b' '..=b'~').contains(&byte))
    );
    for expected in [
        "Allocated: 36864+ B",
        "Apparent: 8392785+ B",
        "Area: allocated bytes",
        "Coverage: partial",
        "Snapshot time: 2027-01-15T08:00:00Z",
        "Mtime: # <1d  : 1d-30d  . >30d  ? unknown",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in {rendered}"
        );
    }
    for (id, glyph) in [
        (scenarios::NEWEST, "#"),
        (scenarios::DAY, ":"),
        (scenarios::OLD, "."),
        (scenarios::MISSING_TIME, "?"),
    ] {
        assert!(
            painted
                .iter()
                .flatten()
                .any(|cell| cell.tile == Some(TileId::Entry(id)) && cell.symbol == glyph)
        );
    }
    let (layout, frame, clip) = terminal_view(
        &seed,
        scenarios::ADJACENT,
        ByteMetric::Allocated,
        STANDARD,
        None,
    );
    let rows = checked_paint(text, &seed, &layout, &frame, clip);
    let day = Some(TileId::Entry(scenarios::DAY));
    let month = Some(TileId::Entry(scenarios::MONTH));
    for id in [scenarios::DAY, scenarios::MONTH] {
        let tile = layout
            .tiles
            .iter()
            .find(|tile| tile.id == TileId::Entry(id))
            .unwrap();
        assert_eq!(tile.style, StyleRole::SiblingGroup(id));
    }
    for target in [day, month] {
        assert!(
            rows.iter()
                .flatten()
                .any(|cell| cell.tile == target && cell.symbol == ":")
        );
    }
    let boundary = |a: &TerminalCell, b: &TerminalCell| {
        ((a.tile, b.tile) == (day, month) || (a.tile, b.tile) == (month, day))
            && matches!(a.symbol.as_ref(), "|" | "-" | "+")
            && matches!(b.symbol.as_ref(), "|" | "-" | "+")
    };
    assert!(
        rows.iter()
            .any(|row| row.windows(2).any(|pair| boundary(&pair[0], &pair[1])))
            || rows
                .windows(2)
                .any(|pair| pair[0].iter().zip(&pair[1]).any(|(a, b)| boundary(a, b)))
    );
}

#[test]
fn utf8_view_resizes_without_broken_graphemes_or_live_controls() {
    let seed = mixed(MixedRevision::Initial);
    let text = TerminalText {
        glyphs: Glyphs::Utf8,
    };
    let legend = text.legend(ByteMetric::Allocated, ByteMetric::Allocated);
    for glyph in scenarios::UTF8_RAMP {
        assert!(legend.contains(glyph));
    }
    let mut saw_combining = false;
    let mut saw_hostile_label = false;
    for size in [WIDE, STANDARD, SMALL_SPLIT, TOO_SMALL] {
        let (layout, frame, clip) =
            terminal_view(&seed, scenarios::ROOT, ByteMetric::Allocated, size, None);
        let rows = checked_paint(text, &seed, &layout, &frame, clip);
        for row in &rows {
            let line: String = row.iter().map(|cell| cell.symbol.as_ref()).collect();
            assert_eq!(line.width(), usize::from(size.0));
            assert!(line.chars().all(|ch| !ch.is_control()));
            saw_hostile_label |= line.contains("\\n\\x1b") || line.contains("\\u{a}\\u{1b}");
            for (x, cell) in row.iter().enumerate().filter(|(_, c)| !c.symbol.is_empty()) {
                assert_eq!(cell.symbol.graphemes(true).count(), 1);
                if cell.symbol.contains('\u{301}') {
                    assert_eq!(cell.symbol, "e\u{301}");
                    saw_combining = true;
                }
                for offset in 1..cell.symbol.width() {
                    assert!(row[x + offset].symbol.is_empty());
                    assert_eq!(row[x + offset].tile, cell.tile);
                }
            }
        }
    }
    assert!(saw_combining, "wide case must paint its combining label");
    assert!(
        saw_hostile_label,
        "wide case must paint the escaped hostile path"
    );
}

#[test]
fn crowded_layout_accounts_for_contiguous_groups_at_both_ratios() {
    let seed = scenarios::crowded_snapshot(Path::new("crowded-fixture"));
    for root in [scenarios::CROWDED_BRANCH, scenarios::CROWDED_NESTED] {
        let mut explicit_tall = None;
        for (pixels, ratio) in [
            (Some((640, 192)), 1.0),
            (Some((640, 384)), 2.0),
            (None, 2.0),
        ] {
            let (layout, frame, clip) =
                terminal_view(&seed, root, ByteMetric::Apparent, STANDARD, pixels);
            assert_eq!(layout.bounds.bottom, 24.0 * ratio);
            checked_paint(
                TerminalText {
                    glyphs: Glyphs::Ascii,
                },
                &seed,
                &layout,
                &frame,
                clip,
            );
            let mut members = HashSet::new();
            for tile in &layout.tiles {
                let TileId::Group(group) = tile.id else {
                    continue;
                };
                assert_eq!(tile.members[0], group.anchor);
                assert!(tile.members.windows(2).all(|ids| ids[1].0 == ids[0].0 + 1));
                let total = tile
                    .members
                    .iter()
                    .map(|id| {
                        assert!(members.insert(*id));
                        let entry = seed.entry(*id).unwrap();
                        assert_eq!(entry.parent, Some(group.parent));
                        apportion(entry.subtree_bytes.apparent)
                    })
                    .sum();
                assert_eq!(tile.weight, Bytes::Known(total));
                let parent = layout
                    .tiles
                    .iter()
                    .find(|tile| tile.id == TileId::Entry(group.parent))
                    .unwrap();
                let ideal = area(parent.rect) * total as f64 / apportion(parent.weight) as f64;
                assert!((ideal - area(tile.rect)).abs() < 0.001);
            }
            assert!(members.len() >= scenarios::CROWD_SIZE as usize);
            if pixels.is_none() {
                assert_eq!(explicit_tall.as_ref(), Some(&(layout, frame)));
            } else if ratio == 2.0 {
                explicit_tall = Some((layout, frame));
            }
        }
    }
}

#[test]
fn capability_changes_styles_without_changing_shared_glyphs() {
    use anstyle::Color;
    let term = |value| Some(OsStr::new(value));
    let truecolor = ColorDepth::resolve(
        ColorChoice::Auto,
        true,
        term("xterm-256color"),
        term("truecolor"),
        None,
    );
    let ansi = ColorDepth::resolve(ColorChoice::Auto, true, term("vt100"), None, None);
    let mono = ColorDepth::resolve(
        ColorChoice::Auto,
        false,
        term("xterm-256color"),
        term("truecolor"),
        None,
    );
    let seed = mixed(MixedRevision::Initial);
    let (layout, frame, clip) = terminal_view(
        &seed,
        scenarios::ROOT,
        ByteMetric::Allocated,
        STANDARD,
        None,
    );
    for glyphs in [Glyphs::Ascii, Glyphs::Utf8] {
        let text = TerminalText { glyphs };
        let plain = text.render(&seed, &layout, &frame, clip, ByteMetric::Allocated);
        for (theme, depth) in [
            (Theme::Dark, truecolor),
            (Theme::Light, truecolor),
            (Theme::Light, ansi),
            (Theme::Light, mono),
        ] {
            let palette = TerminalPalette { theme, depth };
            let style = palette.anstyle(StyleRole::Canvas);
            match (theme, style.get_bg_color()) {
                (Theme::Dark, Some(Color::Rgb(rgb))) => {
                    assert_eq!((rgb.0, rgb.1, rgb.2), (13, 20, 32))
                }
                (Theme::Light, Some(Color::Rgb(rgb))) => {
                    assert_eq!((rgb.0, rgb.1, rgb.2), (247, 249, 253))
                }
                (Theme::Light, Some(Color::Ansi(_))) => assert_eq!(depth, ColorDepth::Ansi16),
                (Theme::Light, None) => assert_eq!(depth, ColorDepth::Monochrome),
                other => panic!("unexpected canvas capability: {other:?}"),
            }
            let decorated = format!("{style}{plain}{style:#}");
            assert_eq!(anstream::adapter::strip_str(&decorated).to_string(), plain);
            assert_eq!(decorated.contains('\x1b'), depth != ColorDepth::Monochrome);
        }
    }
}
