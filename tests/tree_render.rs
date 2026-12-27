#[path = "support/snapshot.rs"]
mod fixture;

use std::{
    fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use unicode_width::UnicodeWidthStr;
use zdirstat::{
    file_type::IconColor,
    index::Index,
    map::Glyphs,
    palette::{ColorDepth, TerminalPalette, Theme},
    scan::NativeSnapshotProvider,
    snapshot::{
        ByteAttribution, ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
        LocalSnapshotProvider, Snapshot, SnapshotTimes,
    },
    tree::{
        IconMode, IndexReadTreeSource, RenderOptions, SnapshotTreeSource, TreeOptions, TreeSort,
        build_snapshot_tree, build_tree, render_tree, render_tree_styled,
        render_tree_styled_with_icons,
    },
};

const VALID_PNG_HEADER: &[u8] =
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00";

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for code in chars.by_ref() {
                if ('@'..='~').contains(&code) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_line<'a>(output: &'a str, needle: &str) -> &'a str {
    output
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("expected a line containing {needle:?} in:\n{output}"))
}

fn assert_no_raw_controls(output: &str) {
    assert!(!output.contains('\x1b'), "unexpected ESC in:\n{output}");
    for line in output.lines() {
        for ch in line.chars() {
            assert!(
                !ch.is_control(),
                "raw control char {ch:?} (U+{:04X}) in line: {line:?}",
                ch as u32
            );
            assert!(
                !matches!(
                    ch,
                    '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}'
                ),
                "raw bidi control {ch:?} (U+{:04X}) in line: {line:?}",
                ch as u32
            );
        }
    }
}

fn known(apparent: u64, allocated: u64) -> ByteSizes {
    ByteSizes {
        apparent: Bytes::Known(apparent),
        allocated: Bytes::Known(allocated),
    }
}

fn make_entry(
    id: u64,
    parent: Option<u64>,
    path: PathBuf,
    kind: EntryKind,
    observed_bytes: ByteSizes,
    subtree_bytes: ByteSizes,
) -> Entry {
    Entry {
        id: EntryId(id),
        parent: parent.map(EntryId),
        path,
        kind,
        object: None,
        observed_bytes,
        subtree_bytes,
        descendants: Counts::default(),
        observed_at: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        modified_at: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        created_at: None,
        coverage: Coverage::Complete,
        stale: false,
    }
}

fn create_icon_and_parity_workspace(root: &Path) {
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::create_dir_all(root.join("dist")).unwrap();
    fs::create_dir_all(root.join("empty_dir")).unwrap();
    fs::create_dir_all(root.join("many")).unwrap();

    // Choose distinct sizes so proportions exercise partial eighth-block bars
    // (e.g., src ~43%, dist ~24%, assets ~13%, etc.) and sort order is unambiguous.
    fs::write(root.join("src/main.rs"), vec![b'r'; 3_000]).unwrap();
    fs::write(root.join("src/nested/leaf.rs"), vec![b'l'; 1_300]).unwrap();
    fs::write(root.join("dist/release.tar.gz"), vec![b'z'; 2_400]).unwrap();
    fs::write(root.join("assets/logo.png"), {
        let mut buf = VALID_PNG_HEADER.to_vec();
        buf.resize(1_300, 0);
        buf
    })
    .unwrap();
    fs::write(root.join("README.md"), vec![b'm'; 700]).unwrap();
    fs::write(root.join("Cargo.toml"), vec![b'c'; 500]).unwrap();

    // Extensionless file containing valid PNG magic bytes for probe_local testing.
    let mut magic_png = VALID_PNG_HEADER.to_vec();
    magic_png.resize(400, 0);
    fs::write(root.join("mystery_image"), &magic_png).unwrap();

    // Extra siblings in `many/` to exercise truncation (`… N more` / `... N more`).
    for idx in 0..6u8 {
        let size = 60 + usize::from(idx) * 10;
        fs::write(root.join(format!("many/item_{idx}.txt")), vec![b'x'; size]).unwrap();
    }
}

// ============================================================================
// 1. Deterministic fixture (tests/support/snapshot.rs)
// ============================================================================

#[test]
fn deterministic_fixture_renders_partial_unknown_and_hardlink_in_utf8_and_ascii() {
    let snapshot = fixture::snapshot(Path::new("seed"));

    // --- Allocated metric (default) ---
    let alloc_tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 3,
            limit: 20,
            summarize: false,
            sort: TreeSort::Size,
            metric: ByteMetric::Allocated,
        },
    )
    .unwrap();

    // UTF-8 Allocated
    let utf8_alloc = render_tree(
        &alloc_tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: false,
        },
    );
    assert_no_raw_controls(&utf8_alloc);
    let lines: Vec<&str> = utf8_alloc.lines().collect();
    assert_eq!(
        lines[0],
        "seed · allocated · sort: size · depth 3 · partial coverage"
    );
    // Root total is 80 B partial (docs 48 + archive 24 + tiny 8; alias is NOT double-counted).
    assert_eq!(lines[1], "80 B partial  100%  ████████████  📂 seed/ (5)");
    assert_eq!(
        lines[2],
        "        48 B   60%  ███████▎░░░░  ├── 📂 docs/ (2)"
    );
    assert_eq!(
        lines[3],
        "        40 B   50%  ██████░░░░░░  │   ├── 📄 old.dat"
    );
    // 8/80 = 10% -> 9.6 -> 10 eighths = 1 full + 2/8 (▎) + 10 empty
    assert_eq!(
        lines[4],
        "         8 B   10%  █▎░░░░░░░░░░  │   └── 📝 current.txt"
    );
    assert_eq!(lines[5], "        24 B   30%  ███▋░░░░░░░░  ├── 📄 archive");
    assert_eq!(lines[6], "         8 B   10%  █▎░░░░░░░░░░  ├── 📄 tiny");
    // Hard-link alias shows 0 B and (hardlink) annotation.
    assert_eq!(
        lines[7],
        "         0 B    0%  ░░░░░░░░░░░░  ├── 📄 alias.dat (hardlink)"
    );
    // Unknown entry shows explicit unavailable size, ? pct, and 12-space blank bar (no fake 0% bar).
    assert_eq!(lines[8], " unavailable     ?                └── 📄 unknown");

    // ASCII Allocated
    let ascii_alloc = render_tree(
        &alloc_tree,
        RenderOptions {
            glyphs: Glyphs::Ascii,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: false,
        },
    );
    assert!(
        ascii_alloc.is_ascii(),
        "expected pure ASCII:\n{ascii_alloc}"
    );
    assert_no_raw_controls(&ascii_alloc);
    let alines: Vec<&str> = ascii_alloc.lines().collect();
    assert_eq!(
        alines[0],
        "seed | allocated | sort: size | depth 3 | partial coverage"
    );
    assert_eq!(alines[1], "80 B partial  100%  ############  seed/ (5)");
    assert_eq!(alines[2], "        48 B   60%  #######-----  |-- docs/ (2)");
    assert_eq!(
        alines[3],
        "        40 B   50%  ######------  |   |-- old.dat"
    );
    assert_eq!(
        alines[4],
        "         8 B   10%  #-----------  |   `-- current.txt"
    );
    assert_eq!(alines[5], "        24 B   30%  ####--------  |-- archive");
    assert_eq!(alines[6], "         8 B   10%  #-----------  |-- tiny");
    assert_eq!(
        alines[7],
        "         0 B    0%  ------------  |-- alias.dat (hardlink)"
    );
    assert_eq!(alines[8], " unavailable     ?                `-- unknown");

    // --- Apparent metric ---
    let apparent_tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 3,
            limit: 20,
            summarize: false,
            sort: TreeSort::Size,
            metric: ByteMetric::Apparent,
        },
    )
    .unwrap();

    // UTF-8 Apparent
    let utf8_apparent = render_tree(
        &apparent_tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: false,
        },
    );
    assert_no_raw_controls(&utf8_apparent);
    let uapp: Vec<&str> = utf8_apparent.lines().collect();
    assert_eq!(
        uapp[0],
        "seed · apparent · sort: size · depth 3 · partial coverage"
    );
    // Root total is 156 B partial (docs 96 + archive 40 + unknown 12 + tiny 8; alias 0 B).
    assert!(
        uapp[1].starts_with("156 B partial  100%  ████████████  📂 seed/"),
        "unexpected root apparent line: {:?}",
        uapp[1]
    );
    let alias_line = find_line(&utf8_apparent, "alias.dat");
    assert!(
        alias_line.contains("0 B") && alias_line.ends_with("alias.dat (hardlink)"),
        "unexpected apparent alias line: {alias_line:?}"
    );
    // In apparent metric, fixture::UNKNOWN has Known(12) -> 12 B and 8% (12/156 = 7.69%).
    let unknown_app_line = find_line(&utf8_apparent, "unknown");
    assert!(
        unknown_app_line.contains("12 B") && unknown_app_line.contains("8%"),
        "unexpected apparent unknown line: {unknown_app_line:?}"
    );
    assert!(
        !unknown_app_line.contains("unavailable"),
        "apparent unknown should have known 12 B: {unknown_app_line:?}"
    );

    // ASCII Apparent
    let ascii_apparent = render_tree(
        &apparent_tree,
        RenderOptions {
            glyphs: Glyphs::Ascii,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: false,
        },
    );
    assert!(
        ascii_apparent.is_ascii(),
        "expected pure ASCII:\n{ascii_apparent}"
    );
    assert!(
        ascii_apparent
            .lines()
            .next()
            .unwrap()
            .contains("apparent | sort: size | depth 3 | partial coverage")
    );
    assert!(ascii_apparent.contains("156 B partial"));
    assert!(find_line(&ascii_apparent, "alias.dat").ends_with("alias.dat (hardlink)"));
    assert!(find_line(&ascii_apparent, "unknown").contains("12 B"));
}

// ============================================================================
// 2. UTF-8 vs ASCII visual & icon contracts (with real tempdir + magic probe)
// ============================================================================

#[test]
fn utf8_vs_ascii_icons_connectors_bars_truncation_and_local_magic_probe() {
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap().join("project");
    create_icon_and_parity_workspace(&root);

    let snapshot = NativeSnapshotProvider.open(&root).unwrap();

    // Use max_depth=3, limit=14 so:
    // - root, src/, dist/, assets/, many/ are expanded (📂)
    // - src/nested/ or empty_dir/ stays collapsed (📁)
    // - many/ has omitted siblings -> exercises `… N more` / `... N more`
    // - all representative file types (.rs, .md, .png, .tar.gz, Cargo.toml, mystery_image) are shown
    let tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 3,
            limit: 14,
            summarize: true,
            sort: TreeSort::Size,
            metric: ByteMetric::Apparent,
        },
    )
    .unwrap();

    // --- UTF-8 + Auto + probe_local: true ---
    let utf8_probed = render_tree(
        &tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: true,
        },
    );
    assert_no_raw_controls(&utf8_probed);

    // Box-drawing connectors
    assert!(
        utf8_probed.contains("├── "),
        "missing ├── in:\n{utf8_probed}"
    );
    assert!(
        utf8_probed.contains("└── "),
        "missing └── in:\n{utf8_probed}"
    );
    assert!(
        utf8_probed.contains("│   "),
        "missing │   in:\n{utf8_probed}"
    );

    // Eighth-block bars (full, partial fractional block, and empty track)
    assert!(
        utf8_probed.contains('█'),
        "missing full block in:\n{utf8_probed}"
    );
    assert!(
        utf8_probed.contains('░'),
        "missing empty block in:\n{utf8_probed}"
    );
    assert!(
        utf8_probed
            .chars()
            .any(|ch| matches!(ch, '▏' | '▎' | '▍' | '▌' | '▋' | '▊' | '▉')),
        "expected at least one partial eighth-block bar glyph in:\n{utf8_probed}"
    );

    // Directory icons (expanded 📂 and collapsed 📁)
    assert!(
        find_line(&utf8_probed, "project/").contains("📂 project/"),
        "expected expanded root icon in:\n{utf8_probed}"
    );
    assert!(
        find_line(&utf8_probed, "src/").contains("📂 src/"),
        "expected expanded src/ icon in:\n{utf8_probed}"
    );
    // `empty_dir/` (or any collapsed dir) uses closed folder icon 📁; ensure at least one 📁 exists.
    // Let's also verify with depth=1 that collapsed dirs unambiguously render 📁.
    let depth1_tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 1,
            limit: 20,
            summarize: false,
            sort: TreeSort::Size,
            metric: ByteMetric::Apparent,
        },
    )
    .unwrap();
    let utf8_depth1 = render_tree(
        &depth1_tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: true,
        },
    );
    assert!(
        find_line(&utf8_depth1, "project/").contains("📂 project/"),
        "root should be expanded:\n{utf8_depth1}"
    );
    assert!(
        find_line(&utf8_depth1, "src/").contains("📁 src/"),
        "depth-1 src/ should be collapsed 📁:\n{utf8_depth1}"
    );

    // Per-type icons on the full tree
    assert!(find_line(&utf8_probed, "main.rs").contains("📜 main.rs"));
    assert!(find_line(&utf8_probed, "README.md").contains("📝 README.md"));
    assert!(find_line(&utf8_probed, "logo.png").contains("📷 logo.png"));
    assert!(find_line(&utf8_probed, "release.tar.gz").contains("📦 release.tar.gz"));
    assert!(find_line(&utf8_probed, "Cargo.toml").contains("🔧 Cargo.toml"));
    // Extensionless PNG gets magic-probed to 📷 when probe_local: true!
    assert!(
        find_line(&utf8_probed, "mystery_image").contains("📷 mystery_image"),
        "expected magic-probed 📷 icon on extensionless PNG:\n{utf8_probed}"
    );
    // Truncation marker in UTF-8
    assert!(
        utf8_probed.contains("… ") && utf8_probed.contains(" more"),
        "expected UTF-8 truncation marker in:\n{utf8_probed}"
    );

    // --- UTF-8 + Auto + probe_local: false ---
    let utf8_no_probe = render_tree(
        &tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Auto,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: false,
        },
    );
    assert!(
        find_line(&utf8_no_probe, "mystery_image").contains("📄 mystery_image"),
        "expected generic 📄 icon without probing:\n{utf8_no_probe}"
    );
    assert!(
        !find_line(&utf8_no_probe, "mystery_image").contains("📷"),
        "must not magic-probe when probe_local is false"
    );
    // Known extensions still get their icons without disk I/O.
    assert!(find_line(&utf8_no_probe, "main.rs").contains("📜 main.rs"));
    assert!(find_line(&utf8_no_probe, "logo.png").contains("📷 logo.png"));

    // --- UTF-8 + Never ---
    let utf8_never = render_tree(
        &tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Never,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: true,
        },
    );
    assert!(!utf8_never.contains('📂') && !utf8_never.contains('📜') && !utf8_never.contains('📷'));
    assert!(
        find_line(&utf8_never, "main.rs").ends_with("├── main.rs")
            || find_line(&utf8_never, "main.rs").ends_with("└── main.rs")
    );

    // --- ASCII + Auto, Always, Never, Nerd, Emoji, Ascii ---
    for icons in [
        IconMode::Auto,
        IconMode::Always,
        IconMode::Never,
        IconMode::Nerd,
        IconMode::Emoji,
        IconMode::Ascii,
    ] {
        let ascii = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Ascii,
                icons,
                bars: true,
                width: Some(90),
                is_tty: false,
                probe_local: true,
            },
        );
        assert!(
            ascii.is_ascii(),
            "non-ASCII char found in ASCII mode ({icons:?}):\n{ascii}"
        );
        assert_no_raw_controls(&ascii);
        assert!(
            ascii.contains("|-- "),
            "missing |-- in ({icons:?}):\n{ascii}"
        );
        assert!(
            ascii.contains("`-- "),
            "missing `-- in ({icons:?}):\n{ascii}"
        );
        assert!(
            ascii.contains("|   "),
            "missing |   in ({icons:?}):\n{ascii}"
        );
        assert!(
            ascii.contains('#'),
            "missing # bar in ({icons:?}):\n{ascii}"
        );
        assert!(
            ascii.contains('-'),
            "missing - bar in ({icons:?}):\n{ascii}"
        );
        assert!(
            ascii.contains("... ") && ascii.contains(" more"),
            "missing ASCII truncation marker in ({icons:?}):\n{ascii}"
        );

        match icons {
            IconMode::Always | IconMode::Nerd | IconMode::Emoji | IconMode::Ascii => {
                assert!(find_line(&ascii, "project/").ends_with("[D] project/ (8)"));
                assert!(find_line(&ascii, "src/").ends_with("[D] src/ (2)"));
                assert!(find_line(&ascii, "main.rs").ends_with("[C] main.rs"));
                assert!(find_line(&ascii, "logo.png").ends_with("[I] logo.png"));
                assert!(find_line(&ascii, "README.md").ends_with("[T] README.md"));
                assert!(find_line(&ascii, "release.tar.gz").ends_with("[Z] release.tar.gz"));
                assert!(find_line(&ascii, "Cargo.toml").ends_with("[G] Cargo.toml"));
                assert!(find_line(&ascii, "mystery_image").ends_with("[I] mystery_image"));
            }
            IconMode::Auto | IconMode::Never => {
                assert!(
                    !ascii.contains("[D]"),
                    "unexpected [D] in {icons:?}:\n{ascii}"
                );
                assert!(
                    !ascii.contains("[C]"),
                    "unexpected [C] in {icons:?}:\n{ascii}"
                );
                assert!(
                    !ascii.contains("[I]"),
                    "unexpected [I] in {icons:?}:\n{ascii}"
                );
            }
        }
    }

    // ASCII + Always + probe_local: false keeps extensionless PNG as [F]
    let ascii_always_no_probe = render_tree(
        &tree,
        RenderOptions {
            glyphs: Glyphs::Ascii,
            icons: IconMode::Always,
            bars: true,
            width: Some(90),
            is_tty: false,
            probe_local: false,
        },
    );
    assert!(ascii_always_no_probe.is_ascii());
    assert!(find_line(&ascii_always_no_probe, "mystery_image").ends_with("[F] mystery_image"));
}

// ============================================================================
// 3. Responsive width, styling palettes, and TTY clipping vs piped output
// ============================================================================

#[test]
fn responsive_widths_bar_toggle_palettes_and_tty_clipping() {
    let long_name =
        "extremely_long_filename_that_exceeds_forty_five_columns_easily_for_clipping.rs";
    let entries = vec![
        make_entry(
            1,
            None,
            PathBuf::from("/workspace/demo"),
            EntryKind::Directory,
            known(0, 0),
            known(10_000, 10_000),
        ),
        make_entry(
            2,
            Some(1),
            PathBuf::from(format!("/workspace/demo/{long_name}")),
            EntryKind::File,
            known(7_500, 7_500),
            known(7_500, 7_500),
        ),
        make_entry(
            3,
            Some(1),
            PathBuf::from("/workspace/demo/small.md"),
            EntryKind::File,
            known(2_000, 2_000),
            known(2_000, 2_000),
        ),
        make_entry(
            4,
            Some(1),
            PathBuf::from("/workspace/demo/tiny.txt"),
            EntryKind::File,
            known(500, 500),
            known(500, 500),
        ),
    ];
    let snapshot = Snapshot::new(
        EntryId(1),
        entries,
        SnapshotTimes {
            started_at: UNIX_EPOCH + Duration::from_secs(1_699_999_990),
            finished_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            reference_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .unwrap();

    // limit=2 with summarize=true omits `tiny.txt` so we also check `… 1 more` alignment across widths.
    let tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 1,
            limit: 2,
            summarize: true,
            sort: TreeSort::Size,
            metric: ByteMetric::Allocated,
        },
    )
    .unwrap();

    // Width 40: no PCT, no BAR
    let w40 = render_tree(
        &tree,
        RenderOptions {
            width: Some(40),
            is_tty: false,
            ..RenderOptions::default()
        },
    );
    let w40_root = w40.lines().nth(1).unwrap();
    assert!(
        !w40_root.contains('%'),
        "width 40 must hide PCT: {w40_root:?}"
    );
    assert!(
        !w40_root.contains('█'),
        "width 40 must hide BAR: {w40_root:?}"
    );
    assert!(w40_root.ends_with("  📂 demo/ (3)"), "got: {w40_root:?}");

    // Width 55: PCT shown, no BAR
    let w55 = render_tree(
        &tree,
        RenderOptions {
            width: Some(55),
            is_tty: false,
            ..RenderOptions::default()
        },
    );
    let w55_root = w55.lines().nth(1).unwrap();
    assert!(
        w55_root.contains("100%"),
        "width 55 must show PCT: {w55_root:?}"
    );
    assert!(
        !w55_root.contains('█'),
        "width 55 must hide BAR: {w55_root:?}"
    );

    // Width 70: 8-col BAR
    let w70 = render_tree(
        &tree,
        RenderOptions {
            width: Some(70),
            is_tty: false,
            ..RenderOptions::default()
        },
    );
    let w70_root = w70.lines().nth(1).unwrap();
    assert!(w70_root.contains("100%"), "got: {w70_root:?}");
    assert_eq!(
        w70_root.chars().filter(|&c| c == '█').count(),
        8,
        "width 70 must use 8-col bar: {w70_root:?}"
    );

    // Width 95: 12-col BAR
    let w95 = render_tree(
        &tree,
        RenderOptions {
            width: Some(95),
            is_tty: false,
            ..RenderOptions::default()
        },
    );
    let w95_root = w95.lines().nth(1).unwrap();
    assert_eq!(
        w95_root.chars().filter(|&c| c == '█').count(),
        12,
        "width 95 must use 12-col bar: {w95_root:?}"
    );

    // Width 120: 16-col BAR
    let w120 = render_tree(
        &tree,
        RenderOptions {
            width: Some(120),
            is_tty: false,
            ..RenderOptions::default()
        },
    );
    let w120_root = w120.lines().nth(1).unwrap();
    assert_eq!(
        w120_root.chars().filter(|&c| c == '█').count(),
        16,
        "width 120 must use 16-col bar: {w120_root:?}"
    );

    // bars: false omits BAR even at width 120 while keeping PCT
    let no_bars = render_tree(
        &tree,
        RenderOptions {
            bars: false,
            width: Some(120),
            is_tty: false,
            ..RenderOptions::default()
        },
    );
    let no_bars_root = no_bars.lines().nth(1).unwrap();
    assert!(no_bars_root.contains("100%"), "got: {no_bars_root:?}");
    assert!(
        !no_bars_root.contains('█'),
        "bars: false must omit bar: {no_bars_root:?}"
    );

    // Verify `… 1 more` connector aligns directly beneath `├── ` at every width
    for rendered in [&w40, &w55, &w70, &w95, &w120, &no_bars] {
        let child_line = rendered.lines().nth(2).unwrap();
        let more_line = rendered.lines().nth(4).unwrap();
        let child_conn_col = child_line[..child_line.find("├── ").unwrap()].width();
        let more_conn_col = more_line[..more_line.find("└── ").unwrap()].width();
        assert_eq!(
            child_conn_col, more_conn_col,
            "more connector misaligned:\n{rendered}"
        );
    }

    // --- Styled output across Theme x ColorDepth ---
    let style_opts = RenderOptions {
        glyphs: Glyphs::Utf8,
        icons: IconMode::Auto,
        bars: true,
        width: Some(95),
        is_tty: false,
        probe_local: false,
    };
    let plain = render_tree(&tree, style_opts);
    assert!(!plain.contains("\x1b["));

    for theme in [Theme::Dark, Theme::Light] {
        // Monochrome (no color) emits ZERO \x1b[ escapes and equals render_tree byte-for-byte.
        let mono_palette = TerminalPalette {
            theme,
            depth: ColorDepth::Monochrome,
        };
        let mono_out = render_tree_styled(
            &tree,
            style_opts,
            |role| mono_palette.anstyle(role),
            |color| mono_palette.size_anstyle(color),
        );
        assert!(
            !mono_out.contains("\x1b["),
            "Monochrome ({theme:?}) emitted ANSI escapes"
        );
        assert_eq!(mono_out, plain);

        // TrueColor and Ansi16 emit ANSI escapes with identical stripped-ANSI column alignment.
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi16] {
            let palette = TerminalPalette { theme, depth };
            let styled = render_tree_styled(
                &tree,
                style_opts,
                |role| palette.anstyle(role),
                |color| palette.size_anstyle(color),
            );
            assert!(
                styled.contains("\x1b["),
                "expected ANSI escapes for ({theme:?}, {depth:?})"
            );
            if depth == ColorDepth::TrueColor {
                assert!(
                    styled.contains("\x1b[38;2;") || styled.contains(";38;2;"),
                    "expected 24-bit TrueColor sequence for {theme:?}"
                );
            } else {
                assert!(
                    !styled.contains("38;2;"),
                    "Ansi16 must not emit TrueColor RGB sequences"
                );
            }
            let stripped = strip_ansi(&styled);
            assert_eq!(
                stripped, plain,
                "stripped ANSI output must match plain output for ({theme:?}, {depth:?})"
            );
            // Every line's display width matches plain line-by-line.
            for (styled_line, plain_line) in styled.lines().zip(plain.lines()) {
                assert_eq!(strip_ansi(styled_line).width(), plain_line.width());
            }
        }
    }

    // Dark vs Light TrueColor produce distinct ANSI palettes while stripping to identical text.
    let dark_tc = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    let light_tc = TerminalPalette {
        theme: Theme::Light,
        depth: ColorDepth::TrueColor,
    };
    let dark_out = render_tree_styled(
        &tree,
        style_opts,
        |role| dark_tc.anstyle(role),
        |color| dark_tc.size_anstyle(color),
    );
    let light_out = render_tree_styled(
        &tree,
        style_opts,
        |role| light_tc.anstyle(role),
        |color| light_tc.size_anstyle(color),
    );
    assert_ne!(
        dark_out, light_out,
        "Dark and Light styled outputs should differ"
    );
    assert_eq!(strip_ansi(&dark_out), strip_ansi(&light_out));

    // --- TTY clipping (is_tty: true, width: Some(45)) vs piped (is_tty: false) ---
    for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
        let tty_opts = RenderOptions {
            glyphs,
            width: Some(45),
            is_tty: true,
            ..RenderOptions::default()
        };
        let tty_plain = render_tree(&tree, tty_opts);
        let tty_styled = render_tree_styled(
            &tree,
            tty_opts,
            |role| dark_tc.anstyle(role),
            |color| dark_tc.size_anstyle(color),
        );
        assert_eq!(strip_ansi(&tty_styled), tty_plain);

        for line in tty_styled.lines() {
            let stripped = strip_ansi(line);
            assert!(
                UnicodeWidthStr::width(stripped.as_str()) <= 44,
                "TTY line exceeded 44 cols ({} cols): {stripped:?}",
                UnicodeWidthStr::width(stripped.as_str())
            );
            if let Some(last_esc) = line.rfind("\x1b[") {
                assert!(
                    line[last_esc..].starts_with("\x1b[0m"),
                    "unclosed ANSI escape on clipped TTY line: {line:?}"
                );
            }
        }
        let clipped_file_line = tty_plain.lines().nth(2).unwrap();
        let expected_ellipsis = match glyphs {
            Glyphs::Utf8 => "…",
            Glyphs::Ascii => "...",
        };
        assert!(
            clipped_file_line.ends_with(expected_ellipsis),
            "expected ellipsis suffix on clipped line ({glyphs:?}): {clipped_file_line:?}"
        );

        // Piped preserves full long filename without clipping
        let piped = render_tree(
            &tree,
            RenderOptions {
                glyphs,
                width: Some(45),
                is_tty: false,
                ..RenderOptions::default()
            },
        );
        let piped_file_line = piped.lines().nth(2).unwrap();
        assert!(
            piped_file_line.ends_with(long_name),
            "piped output must preserve full filename ({glyphs:?}): {piped_file_line:?}"
        );
        assert!(UnicodeWidthStr::width(piped_file_line) > 44);
    }
}

// ============================================================================
// 4. Hostile & wide filenames (controls, ANSI, bidi, CJK + combining, emoji)
// ============================================================================

#[test]
fn hostile_control_chars_and_wide_unicode_names_are_escaped_and_aligned() {
    let entries = vec![
        make_entry(
            1,
            None,
            PathBuf::from("/hostile"),
            EntryKind::Directory,
            known(0, 0),
            known(6_000, 6_000),
        ),
        make_entry(
            2,
            Some(1),
            PathBuf::from("/hostile/line1\nline2\r\ttab.txt"),
            EntryKind::File,
            known(1_500, 1_500),
            known(1_500, 1_500),
        ),
        make_entry(
            3,
            Some(1),
            PathBuf::from("/hostile/\x1b[31mred\x1b[0m.txt"),
            EntryKind::File,
            known(1_200, 1_200),
            known(1_200, 1_200),
        ),
        make_entry(
            4,
            Some(1),
            PathBuf::from("/hostile/\u{202e}evil.txt"),
            EntryKind::File,
            known(1_100, 1_100),
            known(1_100, 1_100),
        ),
        make_entry(
            5,
            Some(1),
            PathBuf::from("/hostile/界-e\u{301}.txt"),
            EntryKind::File,
            known(900, 900),
            known(900, 900),
        ),
        make_entry(
            6,
            Some(1),
            PathBuf::from("/hostile/🚀-rocket.rs"),
            EntryKind::File,
            known(800, 800),
            known(800, 800),
        ),
        make_entry(
            7,
            Some(1),
            PathBuf::from("/hostile/plain.txt"),
            EntryKind::File,
            known(500, 500),
            known(500, 500),
        ),
    ];

    let snapshot = Snapshot::new(
        EntryId(1),
        entries,
        SnapshotTimes {
            started_at: UNIX_EPOCH + Duration::from_secs(1_699_999_990),
            finished_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            reference_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .unwrap();

    let tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 1,
            limit: 20,
            summarize: false,
            sort: TreeSort::Size,
            metric: ByteMetric::Allocated,
        },
    )
    .unwrap();

    for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
        let output = render_tree(
            &tree,
            RenderOptions {
                glyphs,
                icons: IconMode::Auto,
                bars: true,
                width: Some(95),
                is_tty: false,
                probe_local: false,
            },
        );
        assert_no_raw_controls(&output);
        if glyphs == Glyphs::Ascii {
            assert!(
                output.is_ascii(),
                "ASCII output contained non-ASCII:\n{output}"
            );
        }

        // Exact line count: 1 header + 1 root + 6 children = 8 lines (no embedded newlines leaked).
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines.len(),
            8,
            "unexpected line split in ({glyphs:?}):\n{output}"
        );

        // Escaped control & bidi sequences appear visibly
        assert!(
            lines[2].contains(r"line1\nline2\r\ttab.txt"),
            "missing escaped newline/cr/tab in: {:?}",
            lines[2]
        );
        assert!(
            lines[3].contains(r"\x1b[31mred\x1b[0m.txt"),
            "missing escaped ANSI CSI in: {:?}",
            lines[3]
        );
        assert!(
            lines[4].contains(r"\u{202e}evil.txt"),
            "missing escaped bidi override in: {:?}",
            lines[4]
        );

        match glyphs {
            Glyphs::Utf8 => {
                assert!(lines[5].contains("界-e\u{301}.txt"), "got: {:?}", lines[5]);
                assert!(lines[6].contains("🚀-rocket.rs"), "got: {:?}", lines[6]);
            }
            Glyphs::Ascii => {
                assert!(
                    lines[5].contains(r"\u{754c}-e\u{301}.txt"),
                    "got: {:?}",
                    lines[5]
                );
                assert!(
                    lines[6].contains(r"\u{1f680}-rocket.rs"),
                    "got: {:?}",
                    lines[6]
                );
            }
        }

        // Verify aligned columns and bars across every body row using UnicodeWidthStr::width.
        // Every child line (`lines[2..8]`) must start its connector at the exact same display column,
        // and the bar segment must occupy the exact same display column range (12 cols at width=95).
        let (mid_conn, last_conn) = match glyphs {
            Glyphs::Utf8 => ("├── ", "└── "),
            Glyphs::Ascii => ("|-- ", "`-- "),
        };
        let expected_conn_col = lines[2][..lines[2].find(mid_conn).unwrap()].width();
        let root_name_col = lines[1][..lines[1]
            .find(match glyphs {
                Glyphs::Utf8 => "📂 ",
                Glyphs::Ascii => "hostile/",
            })
            .unwrap()]
            .width();
        assert_eq!(
            root_name_col, expected_conn_col,
            "root name column does not align with child connectors ({glyphs:?}):\n{output}"
        );

        for (idx, line) in lines[2..].iter().enumerate() {
            let conn = if idx + 1 == lines[2..].len() {
                last_conn
            } else {
                mid_conn
            };
            let conn_pos = line
                .find(conn)
                .unwrap_or_else(|| panic!("missing connector {conn:?} in {line:?}"));
            let prefix = &line[..conn_pos];
            assert_eq!(
                UnicodeWidthStr::width(prefix),
                expected_conn_col,
                "column/bar misalignment on line {idx} ({glyphs:?}): {line:?}"
            );

            // Split prefix columns: `{SIZE}  {PCT}  {BAR}  ` -> bar ends 2 cols before connector.
            let bar_and_before = prefix.strip_suffix("  ").unwrap();
            let bar_start = bar_and_before.rfind("  ").unwrap() + 2;
            let bar = &bar_and_before[bar_start..];
            assert_eq!(
                UnicodeWidthStr::width(bar),
                12,
                "bar width mismatch on line {idx} ({glyphs:?}): bar={bar:?} line={line:?}"
            );
        }

        // Also verify TTY clipping on wide/hostile names respects display width strictly.
        let clipped = render_tree(
            &tree,
            RenderOptions {
                glyphs,
                icons: IconMode::Auto,
                bars: true,
                width: Some(42),
                is_tty: true,
                probe_local: false,
            },
        );
        assert_no_raw_controls(&clipped);
        for line in clipped.lines() {
            assert!(
                UnicodeWidthStr::width(line) <= 41,
                "clipped hostile/wide line exceeded 41 cols ({} cols): {line:?}",
                UnicodeWidthStr::width(line)
            );
        }
    }
}

// ============================================================================
// 5. Walk (SnapshotTreeSource) vs Local SQLite (IndexReadTreeSource) parity
// ============================================================================

#[test]
fn walk_and_local_sqlite_index_render_byte_for_byte_identical_output() {
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path())
        .unwrap()
        .join("parity_root");
    create_icon_and_parity_workspace(&root);

    // Add a hard link if supported on this platform/FS to verify OncePerObject render parity.
    let _ = fs::hard_link(
        root.join("dist/release.tar.gz"),
        root.join("assets/release_link.tar.gz"),
    );

    // Stabilize mtimes so both scans observe identical timestamps.
    let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let _ = fs::File::options()
        .write(true)
        .open(root.join("README.md"))
        .and_then(|file| file.set_modified(base_time));

    // Source A: live local walk via NativeSnapshotProvider + SnapshotTreeSource
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();

    // Source B: persistent SQLite Index + IndexReadTreeSource
    let db_path = temp.path().join("parity.sqlite3");
    let index = Index::open(&db_path).unwrap();
    let update = index
        .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();

    let read = index.read().unwrap();
    let indexed_root = read
        .by_path(&root, &root)
        .unwrap()
        .expect("indexed root entry must exist")
        .entry;

    for sort in [TreeSort::Size, TreeSort::SizeAscending, TreeSort::Name] {
        for metric in [ByteMetric::Allocated, ByteMetric::Apparent] {
            for summarize in [false, true] {
                for (max_depth, limit) in [(3, 20), (2, 8), (1, 4)] {
                    let tree_opts = TreeOptions {
                        max_depth,
                        limit,
                        summarize,
                        sort,
                        metric,
                    };
                    let mut walk_source = SnapshotTreeSource::new(&snapshot);
                    let mut index_source =
                        IndexReadTreeSource::new(&read, root.clone(), indexed_root.clone());

                    let walk_tree = build_tree(&mut walk_source, tree_opts).unwrap();
                    let index_tree = build_tree(&mut index_source, tree_opts).unwrap();

                    for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
                        let render_opts = RenderOptions {
                            glyphs,
                            icons: IconMode::Auto,
                            bars: true,
                            width: Some(90),
                            is_tty: false,
                            probe_local: false,
                        };
                        let walk_rendered = render_tree(&walk_tree, render_opts);
                        let index_rendered = render_tree(&index_tree, render_opts);

                        assert_eq!(
                            walk_rendered, index_rendered,
                            "walk vs SQLite index rendered output mismatch for \
                         sort={sort:?} metric={metric:?} summarize={summarize} depth={max_depth} limit={limit} glyphs={glyphs:?}"
                        );
                    }
                }
            }
        }
    }
}

// ============================================================================
// 6. Header path truncation on 80-col TTY & symlink `@` symmetry
// ============================================================================

#[test]
fn tty_header_truncation_and_symlink_indicator_symmetry() {
    let long_root = PathBuf::from(
        "/workspace/organization/repositories/zdirstat/worktrees/terminal_file_icons",
    );
    let entries = vec![
        make_entry(
            1,
            None,
            long_root.clone(),
            EntryKind::Directory,
            known(0, 0),
            known(4_096, 4_096),
        ),
        make_entry(
            2,
            Some(1),
            long_root.join("current_link"),
            EntryKind::Symlink,
            known(64, 64),
            known(64, 64),
        ),
        make_entry(
            3,
            Some(1),
            long_root.join("main.rs"),
            EntryKind::File,
            known(4_032, 4_032),
            known(4_032, 4_032),
        ),
    ];
    let snapshot = Snapshot::new(
        EntryId(1),
        entries,
        SnapshotTimes {
            started_at: UNIX_EPOCH + Duration::from_secs(1_699_999_990),
            finished_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            reference_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .unwrap();
    let tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 3,
            limit: 20,
            summarize: false,
            sort: TreeSort::Size,
            metric: ByteMetric::Allocated,
        },
    )
    .unwrap();

    // Long root path on 80-col TTY truncates path on the left while preserving metadata suffix.
    let dark_tc = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    for (glyphs, expected_prefix, expected_suffix) in [
        (Glyphs::Utf8, "…", " · allocated · sort: size · depth 3"),
        (Glyphs::Ascii, "...", " | allocated | sort: size | depth 3"),
    ] {
        let opts = RenderOptions {
            glyphs,
            icons: IconMode::Auto,
            bars: true,
            width: Some(80),
            is_tty: true,
            probe_local: false,
        };
        let plain = render_tree(&tree, opts);
        let styled = render_tree_styled(
            &tree,
            opts,
            |role| dark_tc.anstyle(role),
            |color| dark_tc.size_anstyle(color),
        );
        assert_eq!(strip_ansi(&styled), plain);

        let header = plain.lines().next().unwrap();
        assert!(UnicodeWidthStr::width(header) <= 79, "got: {header:?}");
        assert!(header.starts_with(expected_prefix), "got: {header:?}");
        assert!(header.ends_with(expected_suffix), "got: {header:?}");
    }

    // Symlink `@` symmetry: shown ONLY when no icon/tag is displayed.
    for (glyphs, icons, expected_tail) in [
        (Glyphs::Utf8, IconMode::Auto, "🔗 current_link"),
        (Glyphs::Utf8, IconMode::Always, "🔗 current_link"),
        (Glyphs::Utf8, IconMode::Emoji, "🔗 current_link"),
        (Glyphs::Utf8, IconMode::Nerd, "\u{f0c1} current_link"),
        (Glyphs::Utf8, IconMode::Ascii, "[L] current_link"),
        (Glyphs::Utf8, IconMode::Never, "└── current_link@"),
        (Glyphs::Ascii, IconMode::Auto, "`-- current_link@"),
        (Glyphs::Ascii, IconMode::Always, "[L] current_link"),
        (Glyphs::Ascii, IconMode::Nerd, "[L] current_link"),
        (Glyphs::Ascii, IconMode::Emoji, "[L] current_link"),
        (Glyphs::Ascii, IconMode::Ascii, "[L] current_link"),
        (Glyphs::Ascii, IconMode::Never, "`-- current_link@"),
    ] {
        let out = render_tree(
            &tree,
            RenderOptions {
                glyphs,
                icons,
                bars: true,
                width: Some(90),
                is_tty: false,
                probe_local: false,
            },
        );
        if glyphs == Glyphs::Ascii {
            assert!(out.is_ascii());
        }
        let link_line = find_line(&out, "current_link");
        assert!(
            link_line.ends_with(expected_tail),
            "({glyphs:?}, {icons:?}) expected tail {expected_tail:?}, got {link_line:?}"
        );
    }
}

// ============================================================================
// 7. Nerd Font, Emoji, and ASCII tag icon modes + palette fg icon colors
// ============================================================================

fn assert_no_bg_sgr_codes(rendered: &str) {
    for seq in rendered.split("\x1b[").skip(1) {
        let Some(end) = seq.find('m') else { continue };
        let params: Vec<&str> = seq[..end].split(';').collect();
        let mut idx = 0;
        while idx < params.len() {
            let code = params[idx];
            assert!(
                code != "48" && !matches!(code.parse::<u16>(), Ok(40..=47 | 100..=107)),
                "unexpected background SGR code {code:?} in ESC[{}m:\n{rendered}",
                &seq[..end]
            );
            if code == "38" {
                idx += match params.get(idx + 1).copied() {
                    Some("5") => 3,
                    Some("2") => 5,
                    _ => 1,
                };
            } else {
                idx += 1;
            }
        }
    }
}

#[test]
fn nerd_emoji_and_ascii_icon_modes_with_palette_colors_and_probing() {
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap().join("eza_demo");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("empty_dir")).unwrap();

    fs::write(root.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    fs::write(root.join("src/main.rs"), vec![b'r'; 4_000]).unwrap();
    fs::write(root.join("Cargo.toml"), vec![b'c'; 3_000]).unwrap();
    fs::write(root.join("Dockerfile"), vec![b'd'; 2_500]).unwrap();
    fs::write(root.join("notes.md"), vec![b'm'; 2_000]).unwrap();
    fs::write(root.join("logo.png"), {
        let mut buf = VALID_PNG_HEADER.to_vec();
        buf.resize(1_500, 0);
        buf
    })
    .unwrap();
    fs::write(root.join("release.tar.gz"), vec![b'z'; 1_200]).unwrap();

    // Extensionless file containing PNG magic bytes for probe_local verification.
    let mut magic_png = VALID_PNG_HEADER.to_vec();
    magic_png.resize(900, 0);
    fs::write(root.join("mystery_image"), &magic_png).unwrap();

    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let tree = build_snapshot_tree(
        &snapshot,
        TreeOptions {
            max_depth: 3,
            limit: 30,
            summarize: false,
            sort: TreeSort::Size,
            metric: ByteMetric::Apparent,
        },
    )
    .unwrap();

    // --- IconMode::Nerd with probe_local: true ---
    let nerd_probed = render_tree(
        &tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Nerd,
            bars: true,
            width: Some(95),
            is_tty: false,
            probe_local: true,
        },
    );
    assert_no_raw_controls(&nerd_probed);
    assert!(
        find_line(&nerd_probed, "eza_demo/").contains("\u{f115} eza_demo/"),
        "expected open folder icon on root:\n{nerd_probed}"
    );
    assert!(
        find_line(&nerd_probed, ".git/").contains("\u{e5fb} .git/"),
        "expected .git special directory icon:\n{nerd_probed}"
    );
    assert!(
        find_line(&nerd_probed, "src/").contains("\u{f08de} src/"),
        "expected src special directory icon:\n{nerd_probed}"
    );
    assert!(
        find_line(&nerd_probed, "empty_dir/").contains("\u{e5ff} empty_dir/"),
        "expected collapsed generic folder icon:\n{nerd_probed}"
    );
    assert!(find_line(&nerd_probed, "Cargo.toml").contains("\u{e68b} Cargo.toml"));
    assert!(find_line(&nerd_probed, "Dockerfile").contains("\u{e650} Dockerfile"));
    assert!(find_line(&nerd_probed, "main.rs").contains("\u{e68b} main.rs"));
    assert!(find_line(&nerd_probed, "notes.md").contains("\u{f48a} notes.md"));
    assert!(find_line(&nerd_probed, "logo.png").contains("\u{f1c5} logo.png"));
    assert!(find_line(&nerd_probed, "release.tar.gz").contains("\u{f410} release.tar.gz"));
    assert!(
        find_line(&nerd_probed, "mystery_image").contains("\u{f1c5} mystery_image"),
        "expected magic-probed PNG Nerd Font icon (\\u{{f1c5}}) on extensionless file:\n{nerd_probed}"
    );

    // --- IconMode::Nerd with probe_local: false keeps fallback file icon ---
    let nerd_no_probe = render_tree(
        &tree,
        RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Nerd,
            bars: true,
            width: Some(95),
            is_tty: false,
            probe_local: false,
        },
    );
    assert!(
        find_line(&nerd_no_probe, "mystery_image").contains("\u{f15b} mystery_image"),
        "expected generic file Nerd icon without probing:\n{nerd_no_probe}"
    );

    // --- Styled Nerd icons via render_tree_styled_with_icons + palette.icon_anstyle ---
    let nerd_opts = RenderOptions {
        glyphs: Glyphs::Utf8,
        icons: IconMode::Nerd,
        bars: true,
        width: Some(95),
        is_tty: false,
        probe_local: true,
    };
    let dark_tc = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    let light_tc = TerminalPalette {
        theme: Theme::Light,
        depth: ColorDepth::TrueColor,
    };
    let dark_styled = render_tree_styled_with_icons(
        &tree,
        nerd_opts,
        |role| dark_tc.anstyle(role).bg_color(None),
        |color| dark_tc.size_anstyle(color).bg_color(None),
        |color| dark_tc.icon_anstyle(color),
    );
    let light_styled = render_tree_styled_with_icons(
        &tree,
        nerd_opts,
        |role| light_tc.anstyle(role).bg_color(None),
        |color| light_tc.size_anstyle(color).bg_color(None),
        |color| light_tc.icon_anstyle(color),
    );
    assert!(dark_styled.contains("\x1b["));
    assert!(light_styled.contains("\x1b["));
    assert_no_bg_sgr_codes(&dark_styled);
    assert_no_bg_sgr_codes(&light_styled);
    assert_ne!(dark_styled, light_styled);
    assert_eq!(strip_ansi(&dark_styled), nerd_probed);
    assert_eq!(strip_ansi(&light_styled), nerd_probed);

    // Verify icon glyph itself gets foreground ANSI styling + immediate reset before the space.
    let dark_rs_line = find_line(&dark_styled, "main.rs");
    assert!(
        dark_rs_line.contains("\u{e68b}\x1b[0m main.rs"),
        "expected ANSI fg reset right after Nerd icon glyph: {dark_rs_line:?}"
    );
    let dark_no_icon_color = render_tree_styled(
        &tree,
        nerd_opts,
        |role| dark_tc.anstyle(role).bg_color(None),
        |color| dark_tc.size_anstyle(color).bg_color(None),
    );
    assert_ne!(
        dark_styled, dark_no_icon_color,
        "render_tree_styled_with_icons must apply icon_anstyle fg colors"
    );
    assert_eq!(strip_ansi(&dark_no_icon_color), nerd_probed);

    // Monochrome emits zero escapes.
    let mono = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mono_nerd = render_tree_styled_with_icons(
        &tree,
        nerd_opts,
        |role| mono.anstyle(role),
        |color| mono.size_anstyle(color),
        |color| mono.icon_anstyle(color),
    );
    assert!(!mono_nerd.contains("\x1b["));
    assert_eq!(mono_nerd, nerd_probed);

    // TTY clipping with Nerd icons + ANSI fg color resets cleanly within width - 1.
    let nerd_tty_opts = RenderOptions {
        glyphs: Glyphs::Utf8,
        icons: IconMode::Nerd,
        bars: true,
        width: Some(45),
        is_tty: true,
        probe_local: true,
    };
    let nerd_tty_plain = render_tree(&tree, nerd_tty_opts);
    let nerd_tty_styled = render_tree_styled_with_icons(
        &tree,
        nerd_tty_opts,
        |role| dark_tc.anstyle(role).bg_color(None),
        |color| dark_tc.size_anstyle(color).bg_color(None),
        |color| dark_tc.icon_anstyle(color),
    );
    assert_no_bg_sgr_codes(&nerd_tty_styled);
    assert_eq!(strip_ansi(&nerd_tty_styled), nerd_tty_plain);
    for line in nerd_tty_styled.lines() {
        let stripped = strip_ansi(line);
        assert!(
            UnicodeWidthStr::width(stripped.as_str()) <= 44,
            "clipped Nerd line exceeded 44 cols: {stripped:?}"
        );
        if let Some(last_esc) = line.rfind("\x1b[") {
            assert!(
                line[last_esc..].starts_with("\x1b[0m"),
                "unclosed ANSI escape on clipped Nerd line: {line:?}"
            );
        }
    }

    // --- IconMode::Emoji keeps emojis unstyled (emojis bring their own color) ---
    let emoji_opts = RenderOptions {
        glyphs: Glyphs::Utf8,
        icons: IconMode::Emoji,
        bars: true,
        width: Some(95),
        is_tty: false,
        probe_local: true,
    };
    let emoji_plain = render_tree(&tree, emoji_opts);
    let emoji_styled = render_tree_styled_with_icons(
        &tree,
        emoji_opts,
        |role| dark_tc.anstyle(role).bg_color(None),
        |color| dark_tc.size_anstyle(color).bg_color(None),
        |color| dark_tc.icon_anstyle(color),
    );
    let emoji_no_icon_color = render_tree_styled(
        &tree,
        emoji_opts,
        |role| dark_tc.anstyle(role).bg_color(None),
        |color| dark_tc.size_anstyle(color).bg_color(None),
    );
    assert_eq!(strip_ansi(&emoji_styled), emoji_plain);
    assert!(
        find_line(&emoji_styled, "main.rs").contains("\x1b[0m📜 main.rs"),
        "emoji file icon should stay plain rather than applying icon fg ANSI escapes: {:?}",
        find_line(&emoji_styled, "main.rs")
    );
    let purple_count = format!(
        "{}(1){:#}",
        dark_tc.icon_anstyle(IconColor::Purple),
        dark_tc.icon_anstyle(IconColor::Purple)
    );
    assert!(
        find_line(&emoji_styled, "src/").contains(&purple_count),
        "directory child count should use colorscheme purple in emoji mode: {:?}",
        find_line(&emoji_styled, "src/")
    );
    assert!(
        !find_line(&emoji_no_icon_color, "src/").contains(&purple_count),
        "render_tree_styled without icon_style should keep child counts unstyled"
    );
    assert!(find_line(&emoji_plain, "main.rs").contains("📜 main.rs"));
    assert!(find_line(&emoji_plain, "mystery_image").contains("📷 mystery_image"));

    // --- IconMode::Ascii in UTF-8 mode uses ASCII tags with fg color + UTF-8 connectors ---
    let ascii_tag_opts = RenderOptions {
        glyphs: Glyphs::Utf8,
        icons: IconMode::Ascii,
        bars: true,
        width: Some(95),
        is_tty: false,
        probe_local: true,
    };
    let ascii_tag_plain = render_tree(&tree, ascii_tag_opts);
    let ascii_tag_styled = render_tree_styled_with_icons(
        &tree,
        ascii_tag_opts,
        |role| dark_tc.anstyle(role).bg_color(None),
        |color| dark_tc.size_anstyle(color).bg_color(None),
        |color| dark_tc.icon_anstyle(color),
    );
    assert_no_bg_sgr_codes(&ascii_tag_styled);
    assert_eq!(strip_ansi(&ascii_tag_styled), ascii_tag_plain);
    assert!(ascii_tag_plain.contains("├── "));
    assert!(find_line(&ascii_tag_plain, "src/").contains("[D] src/"));
    assert!(find_line(&ascii_tag_plain, "main.rs").contains("[C] main.rs"));
    assert!(find_line(&ascii_tag_plain, "mystery_image").contains("[I] mystery_image"));
    assert!(find_line(&ascii_tag_plain, "release.tar.gz").contains("[Z] release.tar.gz"));
    assert!(find_line(&ascii_tag_plain, "Cargo.toml").contains("[G] Cargo.toml"));
    assert!(
        find_line(&ascii_tag_styled, "main.rs").contains("[C]\x1b[0m main.rs"),
        "expected colored ASCII tag with reset: {:?}",
        find_line(&ascii_tag_styled, "main.rs")
    );
}
