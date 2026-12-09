#[path = "support/snapshot.rs"]
mod fixture;

use std::{path::Path, time::Duration};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use fixture::{ALIAS, ARCHIVE, DOCS, OLD, RECENT, ROOT, TINY, UNKNOWN, days_ago};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use zdirstat::{
    map::{
        AgeBand, AgeSource, LayoutRect, LayoutRequest, MapLayout, ModificationBytes, TileDetails,
        TileId, Treemap,
    },
    palette::{ColorDepth, TerminalPalette, Theme},
    snapshot::{ByteMetric, ByteSizes, Bytes, Coverage, Snapshot},
    tui::{Glyphs, MapApp, Options, TerminalMapSource},
};

const SPARSE: u64 = 1 << 20;

fn varied_ages() -> Snapshot {
    let seed = fixture::snapshot(Path::new("tree"));
    let now = seed.times().reference_at;
    let sizes = |apparent, allocated| ByteSizes {
        apparent: Bytes::Known(apparent),
        allocated: Bytes::Known(allocated),
    };
    let entries = seed.entries().cloned().map(|mut entry| {
        match entry.id {
            ROOT => {
                entry.subtree_bytes = ByteSizes {
                    apparent: Bytes::Partial(SPARSE + 71),
                    allocated: Bytes::Partial(83),
                };
                entry.created_at = Some(days_ago(100));
            }
            DOCS => {
                entry.subtree_bytes = sizes(SPARSE + 4, 44);
                entry.created_at = Some(days_ago(60));
            }
            RECENT => {
                entry.observed_bytes = sizes(1, 1);
                entry.subtree_bytes = entry.observed_bytes;
                entry.created_at = Some(days_ago(30));
            }
            OLD | ALIAS => {
                entry.observed_bytes = sizes(SPARSE, 40);
                if entry.id == OLD {
                    entry.subtree_bytes = entry.observed_bytes;
                }
            }
            ARCHIVE => {
                entry.modified_at = Some(days_ago(1));
                entry.created_at = Some(days_ago(1));
            }
            TINY => {
                entry.modified_at = Some(now + Duration::from_micros(1));
                entry.created_at = entry.modified_at;
            }
            _ => {}
        }
        entry
    });
    Snapshot::new(
        ROOT,
        entries,
        seed.times(),
        seed.attribution(),
        seed.issues().to_vec(),
    )
    .unwrap()
}

#[test]
fn modification_buckets_reconcile_in_the_active_metric() {
    let snapshot = varied_ages();
    for (metric, old, unknown, missing) in [
        (ByteMetric::Apparent, SPARSE, 20, 0),
        (ByteMetric::Allocated, 40, 8, 1),
    ] {
        let root = ModificationBytes::for_directory(&snapshot, ROOT, metric).unwrap();
        let middle = if metric == ByteMetric::Apparent {
            40
        } else {
            24
        };
        assert_eq!(root.total, Bytes::Partial(1 + middle + old + unknown + 10));
        assert_eq!(root.coverage, Coverage::Partial);
        assert_eq!(
            (
                root.recent,
                root.middle,
                root.old,
                root.unknown_mtime,
                root.other
            ),
            (1, middle, old, unknown, 10)
        );
        assert_eq!(root.unattributed, 0);
        assert_eq!(root.files_with_incomplete_sizes, missing);

        let nested = ModificationBytes::for_directory(&snapshot, DOCS, metric).unwrap();
        assert_eq!(nested.total, Bytes::Known(old + 4));
        assert_eq!(nested.coverage, Coverage::Complete);
        assert_eq!((nested.recent, nested.old, nested.other), (1, old, 3));
    }
    assert!(ModificationBytes::for_directory(&snapshot, UNKNOWN, ByteMetric::Allocated).is_none());
}

#[test]
fn modification_buckets_use_inclusive_middle_band_boundaries() {
    let seed = fixture::snapshot(Path::new("tree"));
    let reference = seed.times().reference_at;
    let day = Duration::from_secs(86_400);
    let tick = Duration::from_micros(1);
    for (age, buckets) in [
        (day - tick, (32, 0, 64)),
        (day, (0, 32, 64)),
        (day * 30, (0, 32, 64)),
        (day * 30 + tick, (0, 0, 96)),
    ] {
        let entries = seed.entries().cloned().map(|mut entry| {
            if entry.id == RECENT {
                entry.modified_at = Some(reference - age);
            }
            entry
        });
        let snapshot =
            Snapshot::new(ROOT, entries, seed.times(), seed.attribution(), vec![]).unwrap();
        let result =
            ModificationBytes::for_directory(&snapshot, DOCS, ByteMetric::Apparent).unwrap();
        assert_eq!(
            (result.recent, result.middle, result.old),
            buckets,
            "{age:?}"
        );
    }
}

#[test]
fn birth_overlay_uses_descendant_creation_and_preserves_map_identity() {
    let snapshot = varied_ages();
    for (width, height) in [(2000.0, 1000.0), (12.0, 8.0)] {
        let request = LayoutRequest {
            root: ROOT,
            metric: ByteMetric::Allocated,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: width,
                bottom: height,
            },
        };
        let renderer = Treemap::default();
        let modification = renderer.layout(&snapshot, request).unwrap();
        let birth = renderer
            .with_age_source(AgeSource::Birth)
            .layout(&snapshot, request)
            .unwrap();
        assert_eq!(modification.metric, birth.metric);
        assert_eq!(modification.tiles.len(), birth.tiles.len());
        for (before, after) in modification.tiles.iter().zip(&birth.tiles) {
            assert_eq!(before.id, after.id);
            assert_eq!(before.weight, after.weight);
            assert_eq!(before.rect, after.rect);
            assert_eq!(before.style, after.style);
            assert_eq!(before.members, after.members);
            assert_eq!(after.details(&snapshot).unwrap().age.age, after.age);
        }
        assert_eq!(modification.tiles[0].age.band, AgeBand::Recent);
        assert_eq!(birth.tiles[0].age.band, AgeBand::Old);
        assert_eq!(birth.tiles[0].age.timestamp, Some(days_ago(60)));
        assert_eq!(birth.tiles[0].age.coverage, Coverage::Partial);
        if width == 12.0 {
            assert!(
                birth
                    .tiles
                    .iter()
                    .any(|tile| matches!(tile.id, TileId::Group(_)))
            );
        }
    }
    let docs = TileDetails::for_entry_with_age(&snapshot, DOCS, AgeSource::Birth).unwrap();
    assert_eq!(docs.age.age.timestamp, Some(days_ago(30)));
    assert_eq!(docs.age.age.band, AgeBand::Middle);
    assert_eq!(docs.age.age.coverage, Coverage::Partial);
    assert_eq!(docs.entry.unwrap().created_at, Some(days_ago(60)));
    let root = TileDetails::for_entry_with_age(&snapshot, ROOT, AgeSource::Birth).unwrap();
    assert!(root.age.missing_timestamp && root.age.future_timestamp && root.age.incomplete_scan);
    for (id, band) in [
        (ARCHIVE, AgeBand::Middle),
        (OLD, AgeBand::Unknown),
        (TINY, AgeBand::Unknown),
    ] {
        assert_eq!(
            TileDetails::for_entry_with_age(&snapshot, id, AgeSource::Birth)
                .unwrap()
                .age
                .age
                .band,
            band
        );
    }
}

#[test]
fn unavailable_and_saturated_sizes_stay_explicit() {
    let seed = varied_ages();
    for (total, leaf, coverage, unattributed) in [
        (Bytes::Unknown, Bytes::Unknown, Coverage::Unobserved, 0),
        (
            Bytes::Partial(u64::MAX),
            Bytes::Known(u64::MAX),
            Coverage::Partial,
            u64::MAX,
        ),
    ] {
        let entries = seed.entries().cloned().map(|mut entry| {
            entry.subtree_bytes.allocated = if entry.id == ROOT {
                total
            } else if total == Bytes::Unknown || entry.id == OLD {
                leaf
            } else {
                entry.subtree_bytes.allocated
            };
            entry
        });
        let snapshot =
            Snapshot::new(ROOT, entries, seed.times(), seed.attribution(), vec![]).unwrap();
        let result =
            ModificationBytes::for_directory(&snapshot, ROOT, ByteMetric::Allocated).unwrap();
        assert_eq!(
            (result.total, result.coverage, result.unattributed),
            (total, coverage, unattributed)
        );
        assert_eq!(
            result.recent + result.middle + result.old + result.unknown_mtime + result.other,
            0
        );
    }
}

#[test]
fn tui_toggle_and_details_use_the_production_map() {
    let snapshot = varied_ages();
    for (width, height, glyphs) in [(120, 40, Glyphs::Utf8), (80, 24, Glyphs::Ascii)] {
        let area = Rect::new(0, 0, width, height);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut app = MapApp::new(
            &snapshot,
            Options {
                glyphs,
                mouse: false,
                ..Options::default()
            },
            TerminalMapSource::new(TerminalPalette {
                theme: Theme::Dark,
                depth: ColorDepth::Monochrome,
            }),
        );
        let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let read = |app: &mut MapApp<'_, TerminalMapSource>,
                    terminal: &mut Terminal<TestBackend>| {
            terminal
                .draw(|frame| app.draw(frame, 2.0).unwrap())
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let original = read(&mut app, &mut terminal);
        assert!(original.iter().any(|row| row.contains("Mtime:")));
        assert!(!original.iter().any(|row| row.contains("Mtime by bytes")));
        assert!(original.last().unwrap().contains("a Age"));
        app.event(press(KeyCode::Char('d')), area, 2.0).unwrap();
        let mut details = read(&mut app, &mut terminal);
        for code in [KeyCode::PageDown, KeyCode::End] {
            app.event(press(code), area, 2.0).unwrap();
            details.extend(read(&mut app, &mut terminal));
        }
        let details = details
            .iter()
            .map(|row| row.trim_end())
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "Mtime by bytes (allocated)",
            "<24h:\n1 B",
            ">30d:\n40 B",
            "Unknown mtime:\n8 B",
            "Overhead / non-file:\n10 B",
            "Total:\n83 B partial",
            "Files with incomplete sizes:\n1",
        ] {
            assert!(
                details.contains(expected),
                "{expected} missing from {details}"
            );
        }
        for code in [KeyCode::Esc, KeyCode::Right, KeyCode::Char('+')] {
            app.event(press(code), area, 2.0).unwrap();
        }
        let selection = app.state().selection();
        assert!(selection.is_some());
        let viewport = app.state().viewport();
        let before = read(&mut app, &mut terminal);
        app.event(press(KeyCode::Char('a')), area, 2.0).unwrap();
        let after = read(&mut app, &mut terminal);
        assert!(after.iter().any(|row| row.contains("Birth:")));
        assert_eq!(before[1], after[1]);
        assert_ne!(
            &before[4..usize::from(height / 2)],
            &after[4..usize::from(height / 2)]
        );
        assert_eq!(app.state().selection(), selection);
        assert_eq!(app.state().viewport(), viewport);
        assert_eq!(app.state().root(), ROOT);
        for code in [KeyCode::Char('?'), KeyCode::Char('a'), KeyCode::Esc] {
            app.event(press(code), area, 2.0).unwrap();
        }
        assert_eq!(read(&mut app, &mut terminal), after);
        app.event(press(KeyCode::Char('a')), area, 2.0).unwrap();
        assert_eq!(read(&mut app, &mut terminal), before);
    }
}

#[test]
fn birth_details_distinguish_directory_metadata_and_use_fallback_bytes() {
    let seed = varied_ages();
    let entries = seed.entries().cloned().map(|mut entry| {
        entry.subtree_bytes.allocated = Bytes::Unknown;
        entry.observed_bytes.allocated = Bytes::Unknown;
        if entry.id == DOCS {
            entry.modified_at = Some(std::time::UNIX_EPOCH - Duration::from_millis(125));
        }
        entry
    });
    let snapshot = Snapshot::new(
        ROOT,
        entries,
        seed.times(),
        seed.attribution(),
        seed.issues().to_vec(),
    )
    .unwrap();
    let mut app = MapApp::new(
        &snapshot,
        Options {
            age_source: AgeSource::Birth,
            ..Options::default()
        },
        TerminalMapSource::new(TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        }),
    );
    let area = Rect::new(0, 0, 100, 60);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    for code in [
        KeyCode::Char('e'),
        KeyCode::Down,
        KeyCode::Down,
        KeyCode::Char('d'),
    ] {
        let event = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        app.event(event, area, 2.0).unwrap();
    }
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .chunks(usize::from(area.width))
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let date = |value| {
        chrono::DateTime::<chrono::Local>::from(value)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    };
    let entry = snapshot.entry(DOCS).unwrap();
    let timestamp = |label, value| format!("{label}:\n{}", date(value));
    for expected in [
        "Apparent bytes (fallback)".to_owned(),
        "Mtime by bytes (apparent)".into(),
        ">30d:\n1.0 MiB".into(),
        "Earliest known descendant creation:".into(),
        "Age coverage:\npartial".into(),
        timestamp("Modified", entry.modified_at.unwrap()),
        timestamp("Created", entry.created_at.unwrap()),
    ] {
        assert!(
            screen.contains(&expected),
            "{expected} missing from {screen}"
        );
    }
    assert!(!screen.contains("UTC epoch s"));
    for seconds in [-1, 1_794_816_000] {
        let offset = chrono::DateTime::from_timestamp(seconds, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%:z")
            .to_string();
        assert!(!screen.contains(&format!(" {offset}")));
    }
}
