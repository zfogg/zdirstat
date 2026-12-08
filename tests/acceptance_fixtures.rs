#[path = "support/disposable_tree.rs"]
mod disposable_tree;
#[path = "support/map.rs"]
mod map;
#[path = "support/scenarios.rs"]
mod scenarios;
#[path = "support/snapshot.rs"]
mod snapshot;

use std::{fs, io::ErrorKind, path::Path, time::Duration};

use zdirstat::{
    map::{AgeBand, CellRect, CellTile, TerminalFrame, TileId},
    snapshot::{ByteMetric, Bytes, Coverage, EntryKind, LocalSnapshotProvider},
};

use disposable_tree::{DisposableTree, HOSTILE_NAME, SPARSE_BYTES, WIDE_NAME};
use scenarios::{InjectedSnapshot, MixedRevision};
use snapshot::{days_ago, reference_time};

#[test]
fn disposable_tree_has_fixed_observations_and_cleans_up() {
    let tree = DisposableTree::new().unwrap();
    let root = tree.root();
    let empty = tree.empty_root();
    let old = root.join("mixed/old.dat");
    let alias = root.join("old-link.dat");
    let sparse = root.join("sparse.dat");
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    assert_eq!(fs::metadata(sparse).unwrap().len(), SPARSE_BYTES);
    let mut bytes = 0;
    for (relative, mtime) in [
        ("mixed/old.dat", days_ago(45)),
        ("adjacent/day.txt", days_ago(1)),
        ("adjacent/month.txt", days_ago(30)),
        ("sparse.dat", days_ago(31)),
    ] {
        let metadata = fs::metadata(root.join(relative)).unwrap();
        assert_eq!(metadata.modified().unwrap(), mtime, "{relative}");
        bytes += metadata.len();
    }
    let wide = fs::metadata(root.join("mixed").join(WIDE_NAME)).unwrap();
    assert_eq!(
        wide.modified().unwrap(),
        reference_time() - Duration::from_secs(60)
    );
    bytes += wide.len();
    if cfg!(unix) {
        bytes += fs::metadata(root.join(HOSTILE_NAME)).unwrap().len();
    }
    assert_eq!(bytes, tree.expected_file_bytes());
    if tree.hard_link {
        fs::write(&alias, "same object").unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"same object");
    } else {
        assert!(!alias.exists());
    }
    eprintln!(
        "fixture capabilities: sparse={}, hard_link={}",
        tree.sparse, tree.hard_link
    );
    drop(tree);
    assert!(!root.parent().unwrap().exists());
}

#[test]
fn mixed_accounting_keeps_clock_metric_and_partial_status() {
    let root = Path::new("mixed-fixture");
    let provider = InjectedSnapshot(scenarios::mixed_snapshot(root, MixedRevision::Initial));
    let snapshot = provider.open(root).unwrap();
    assert_eq!(
        provider.open(Path::new("absent")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(snapshot.times().reference_at, reference_time());
    assert_eq!(snapshot.root().coverage, Coverage::Partial);
    assert_eq!(snapshot.root().descendants.files, 8);
    for (metric, expected) in [
        (ByteMetric::Apparent, Bytes::Partial(8_392_785)),
        (ByteMetric::Allocated, Bytes::Partial(36_864)),
    ] {
        let files = snapshot
            .entries()
            .filter(|entry| entry.kind == EntryKind::File);
        let sum = files
            .map(|entry| match entry.subtree_bytes.get(metric) {
                Bytes::Known(bytes) => bytes,
                other => panic!("unexpected {metric:?} size of {:?}: {other:?}", entry.path),
            })
            .sum();
        assert_eq!(snapshot.root().subtree_bytes.get(metric), expected);
        assert_eq!(Bytes::Partial(sum), expected);
    }

    let sparse = snapshot.entry(scenarios::SPARSE).unwrap().subtree_bytes;
    let old = snapshot.entry(scenarios::OLD).unwrap();
    assert_eq!(
        (sparse.apparent, old.subtree_bytes.apparent),
        (Bytes::Known(8_388_608), Bytes::Known(4096))
    );
    assert_eq!(
        (sparse.allocated, old.subtree_bytes.allocated),
        (Bytes::Known(4096), Bytes::Known(8192))
    );
    let alias = snapshot.entry(scenarios::ALIAS).unwrap();
    assert_eq!(alias.object, old.object);
    assert_eq!(alias.observed_bytes, old.observed_bytes);
    assert_eq!(
        (alias.subtree_bytes.apparent, alias.subtree_bytes.allocated),
        (Bytes::Known(0), Bytes::Known(0))
    );
    assert_eq!(snapshot.issues()[0].path, root.join("mixed/blocked"));
    assert_eq!(snapshot.issues()[0].kind, ErrorKind::PermissionDenied);
}

#[test]
fn age_inputs_pin_exact_boundaries_and_newest_file_deletion() {
    let root = Path::new("age-fixture");
    let before = scenarios::mixed_snapshot(root, MixedRevision::Initial);
    let after = scenarios::mixed_snapshot(root, MixedRevision::NewestRemoved);
    let reference = before.times().reference_at;
    assert_eq!(before.times(), after.times());
    for (id, seconds) in [(scenarios::DAY, 86_400), (scenarios::MONTH, 2_592_000)] {
        let modified = before.entry(id).unwrap().modified_at.unwrap();
        assert_eq!(
            reference.duration_since(modified).unwrap(),
            Duration::from_secs(seconds)
        );
    }
    let missing = before.entry(scenarios::MISSING_TIME).unwrap();
    assert_eq!(missing.modified_at, None);
    assert_eq!(missing.observed_at, Some(reference));
    assert!(!missing.stale);
    assert!(
        before
            .entry(scenarios::FUTURE)
            .unwrap()
            .modified_at
            .unwrap()
            > reference
    );
    let recent = before.entry(scenarios::NEWEST).unwrap();
    assert_eq!(recent.subtree_bytes.apparent, Bytes::Known(1));
    assert!(after.entry(recent.id).is_none());
    assert_eq!(
        before.entry(scenarios::MIXED).unwrap().modified_at,
        after.entry(scenarios::MIXED).unwrap().modified_at
    );
    assert_eq!(
        after
            .entry(scenarios::MIXED)
            .unwrap()
            .subtree_bytes
            .apparent,
        Bytes::Partial(4096)
    );
    // The directory should display Old after removal, with unchanged partial coverage.
    assert_eq!(
        after.entry(scenarios::OLD).unwrap().modified_at,
        Some(days_ago(45))
    );
    assert_eq!(missing.coverage, Coverage::Complete);
    assert_eq!(
        scenarios::AGE_CASES.len(),
        before
            .entries()
            .filter(|entry| entry.kind == EntryKind::File || entry.id == scenarios::MIXED)
            .count()
    );
}

#[test]
fn crowded_and_empty_inputs_have_exact_known_totals() {
    let snapshot = scenarios::crowded_snapshot(Path::new("crowded-fixture"));
    assert_eq!(snapshot.entries().len(), 4101);
    assert_eq!(
        snapshot.root().subtree_bytes.allocated,
        Bytes::Known(36_864)
    );
    for (parent, total) in [
        (scenarios::CROWDED_BRANCH, 36_864),
        (scenarios::CROWDED_NESTED, 18_432),
    ] {
        let weights = snapshot
            .entries()
            .filter(|entry| entry.parent == Some(parent));
        assert_eq!(
            weights
                .filter(|entry| entry.subtree_bytes.apparent == Bytes::Known(1))
                .count(),
            2048
        );
        assert_eq!(
            snapshot.entry(parent).unwrap().subtree_bytes.apparent,
            Bytes::Known(total)
        );
    }

    let empty = scenarios::empty_snapshot(Path::new("empty-fixture"));
    assert_eq!(empty.entries().len(), 1);
    assert_eq!(empty.root().subtree_bytes.apparent, Bytes::Known(0));
    assert_eq!(empty.root().coverage, Coverage::Complete);
    assert!(empty.issues().is_empty());
}

#[test]
fn nested_seed_keeps_age_roles_and_named_terminal_hit_targets() {
    let seed = snapshot::snapshot(Path::new("nested-seed"));
    let layout = map::layout();
    assert_eq!(
        seed.root().subtree_bytes.get(layout.metric),
        Bytes::Partial(80)
    );
    assert_eq!(seed.entry(snapshot::UNKNOWN).unwrap().modified_at, None);
    let glyphs = |band| {
        let index = match band {
            AgeBand::Recent => 0,
            AgeBand::Middle => 1,
            AgeBand::Old => 2,
            AgeBand::Unknown => 3,
        };
        (scenarios::ASCII_RAMP[index], scenarios::UTF8_RAMP[index])
    };
    assert_eq!(
        layout
            .tiles
            .iter()
            .map(|tile| glyphs(tile.age.band))
            .collect::<Vec<_>>(),
        [('#', '▓'), ('.', '░'), ('#', '▓'), (':', '▒'), ('.', '░')]
    );
    assert_eq!(glyphs(AgeBand::Unknown), ('?', '·'));

    let docs = TileId::Entry(snapshot::DOCS);
    let newest = TileId::Entry(snapshot::RECENT);
    let old = TileId::Entry(snapshot::OLD);
    let archive = TileId::Entry(snapshot::ARCHIVE);
    let group = map::SMALL_ITEMS;
    let tile = |id, left, top, right, bottom| CellTile {
        id,
        rect: CellRect {
            left,
            top,
            right,
            bottom,
        },
    };

    // Feed the frame pre-snapped boundaries from the hand-authored geometry.
    for ((width, height), docs_right, archive_right, old_bottom) in [
        (scenarios::WIDE, 72, 108, 33),
        (scenarios::STANDARD, 48, 72, 20),
        (scenarios::SMALL_SPLIT, 24, 36, 10),
    ] {
        let frame = TerminalFrame::new(vec![
            tile(docs, 0, 0, docs_right, height),
            tile(old, 0, 0, docs_right, old_bottom),
            tile(newest, 0, old_bottom, docs_right, height),
            tile(archive, docs_right, 0, archive_right, height),
            tile(group, archive_right, 0, width, height),
        ]);
        assert_eq!(frame.hit_test(docs_right - 1, old_bottom - 1), Some(old));
        assert_eq!(frame.hit_test(docs_right - 1, old_bottom), Some(newest));
        assert_eq!(frame.hit_test(docs_right, old_bottom), Some(archive));
        assert_eq!(frame.hit_test(archive_right, old_bottom), Some(group));
        assert_eq!(frame.hit_test(width, height - 1), None);
        assert_eq!(frame.hit_test(width - 1, height), None);
    }

    // At the smallest size the documented summary view has no map hit targets.
    let (width, height) = scenarios::TOO_SMALL;
    let summary = TerminalFrame::new(Vec::new());
    assert_eq!(summary.hit_test(width - 1, height - 1), None);
}
