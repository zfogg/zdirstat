#[path = "support/snapshot.rs"]
mod fixture;

use std::{ffi::OsStr, fs, ops::ControlFlow, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, layout::Rect, style::Style};
use zdirstat::{
    archive::open_archive,
    file_type::{FileIcon, FileTypeIndex, SuffixRules, TypeKey, TypeSort, basename_icon},
    index::Index,
    map::Glyphs,
    scan::NativeSnapshotProvider,
    snapshot::{ByteMetric, Bytes, EntryId, LocalSnapshotProvider, Snapshot},
    tui::{
        input::{Action, Context, Input, Mode},
        types::{TypeIntent, TypePaint, TypePanel},
    },
};

fn key(filename: &str) -> TypeKey {
    SuffixRules.classify(Path::new(filename))
}

#[test]
fn filename_matrix_preserves_cohorts_and_treats_mime_as_a_hint() {
    let cases = [
        ("report.final.PDF", Some("pdf")),
        (".config.toml", Some("toml")),
        ("README", None),
        (".profile", None),
        ("backup.TAR.GZ", Some("tar.gz")),
        ("backup.tar.Bz2", Some("tar.bz2")),
        ("backup.tar.XZ", Some("tar.xz")),
        ("backup.tar.ZST", Some("tar.zst")),
        ("template.c.j2", Some("c.j2")),
        ("template.C.J2", Some("c.j2")),
        ("notes.v2.j2", Some("j2")),
        ("template.ac.j2", Some("j2")),
        ("backup.at ar.gz", Some("gz")),
        ("backup.notar.gz", Some("gz")),
        ("backup.gz", Some("gz")),
        ("data.custom", Some("custom")),
        ("types.D.TS", Some("d.ts")),
        (".d.ts", Some("ts")),
        ("report.v1.2", None),
        ("archive.000", None),
        ("archive.0x2", Some("0x2")),
        ("trailing.", None),
        ("Makefile", None),
        (".ENV", None),
        ("file.Ж", Some("Ж")),
    ];
    for (filename, expected) in cases {
        assert_eq!(
            key(filename).extension(),
            expected.map(OsStr::new),
            "{filename}"
        );
    }
    for (filename, expected) in [
        ("doc.pdf", Some("application/pdf")),
        ("a.PNG", Some("image/png")),
        ("a.txt", Some("text/plain")),
        ("a.md", None),
        ("a.unknown-zdirstat", None),
        ("a.tar.gz", None),
    ] {
        assert_eq!(key(filename).mime_hint(), expected, "{filename}");
    }
    assert_eq!(basename_icon(Path::new("Makefile")), Some(FileIcon::Code));
    assert_eq!(basename_icon(Path::new(".env")), Some(FileIcon::Text));
    assert_eq!(FileIcon::Image.glyph(false), "[I]");
    assert_ne!(FileIcon::Image.glyph(true), FileIcon::Image.glyph(false));
}

#[cfg(unix)]
#[test]
fn non_unicode_basename_and_suffix_do_not_collapse_into_a_display_key() {
    use std::os::unix::ffi::OsStrExt as _;

    let classify = |bytes| SuffixRules.classify(Path::new(OsStr::from_bytes(bytes)));
    assert_eq!(classify(b"native\xff.TAR.GZ"), key("native.tar.gz"));
    let first = classify(b"native.\xffX");
    let second = classify(b"native.\xfeX");
    assert_ne!(first, second);
    assert_eq!(first.extension(), Some(OsStr::from_bytes(b"\xffx")));
    assert_eq!(second.extension(), Some(OsStr::from_bytes(b"\xfex")));
    assert_eq!(first.mime_hint(), None);
}

#[test]
fn attributed_totals_and_directory_highlights_follow_the_browse_scope() {
    let fixture = fixture::snapshot(Path::new("disk"));
    let snapshot = Snapshot::new(
        fixture.root().id,
        fixture.entries().cloned().map(|mut entry| {
            if entry.id == fixture::ALIAS {
                entry.path.set_extension("custom");
            }
            entry
        }),
        fixture.times(),
        fixture.attribution(),
        fixture.issues().to_vec(),
    )
    .unwrap();
    let types = FileTypeIndex::new(&snapshot, fixture::ROOT, SuffixRules).unwrap();
    let original = types.key_for(fixture::OLD).unwrap();
    let alias = types.key_for(fixture::ALIAS).unwrap();
    assert_ne!(original, alias);
    assert!(types.contains(original, fixture::DOCS));
    assert!(!types.contains(alias, fixture::DOCS));
    assert_eq!(types.coverage(), snapshot.root().coverage);
    for metric in [ByteMetric::Apparent, ByteMetric::Allocated] {
        let rows = types.rows(metric, TypeSort::Size);
        let mut sum = 0;
        for row in rows {
            sum += match row.sizes.get(metric) {
                Bytes::Partial(bytes) => bytes,
                Bytes::Unknown => 0,
                other => panic!("partial root gave a complete group: {other:?}"),
            };
        }
        assert_eq!(
            Bytes::Partial(sum),
            snapshot.root().subtree_bytes.get(metric)
        );
        assert_eq!(
            types.row(alias).unwrap().sizes.get(metric),
            Bytes::Partial(0)
        );
    }
    let docs = FileTypeIndex::new(&snapshot, fixture::DOCS, SuffixRules).unwrap();
    assert_eq!(docs.members(original), &[fixture::OLD]);
    assert!(docs.members(alias).is_empty());
    assert_eq!(docs.row(original).unwrap().sizes.apparent, Bytes::Known(64));
}

#[test]
fn committed_memberships_are_revision_pinned_and_match_snapshot_accounting() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("disk");
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("photo.PNG"), [1; 1024]).unwrap();
    fs::hard_link(root.join("photo.PNG"), root.join("nested/alias.PDF")).unwrap();
    fs::write(root.join("nested/more.pdf"), b"not a PDF").unwrap();
    fs::write(root.join("Makefile"), []).unwrap();
    let db = Index::open(temp.path().join("index.sqlite")).unwrap();
    let refresh = || {
        let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[update]).unwrap().unwrap().revision
    };
    let first = refresh();
    let pinned = db.read().unwrap();
    let (snapshot, types) = pinned
        .snapshot_with_file_types(&root, None)
        .unwrap()
        .unwrap();
    let from_snapshot = FileTypeIndex::new(&snapshot, snapshot.root().id, SuffixRules).unwrap();
    assert_eq!(types.scope().revision, Some(first));
    for name in ["a.PDF", "x.png", "Makefile"] {
        let key = key(name);
        assert_eq!(types.members(&key), from_snapshot.members(&key));
        assert_eq!(
            types.row(&key).unwrap().sizes,
            from_snapshot.row(&key).unwrap().sizes
        );
        let by_suffix = pinned
            .entries_by_extension(&root, key.extension(), None, 10)
            .unwrap();
        assert_eq!(
            by_suffix.iter().map(|row| row.entry.id).collect::<Vec<_>>(),
            types.members(&key)
        );
    }
    let nested = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("nested"))
        .unwrap();
    let (_, scoped) = pinned
        .snapshot_with_file_types(&root, Some(nested.id))
        .unwrap()
        .unwrap();
    assert_eq!(scoped.members(&key("a.pdf")).len(), 2);
    assert!(scoped.members(&key("a.png")).is_empty());
    fs::write(root.join("nested/later.pdf"), b"later").unwrap();
    let second = refresh();
    assert!(second > first);
    let (_, old) = pinned
        .snapshot_with_file_types(&root, Some(nested.id))
        .unwrap()
        .unwrap();
    assert_eq!(old.members(&key("a.pdf")).len(), 2);
    let (_, new) = db
        .read()
        .unwrap()
        .snapshot_with_file_types(&root, Some(nested.id))
        .unwrap()
        .unwrap();
    assert_eq!(new.scope().revision, Some(second));
    assert_eq!(new.members(&key("a.pdf")).len(), 3);
}

fn press(panel: &mut TypePanel, input: &mut Input, code: KeyCode, area: Rect) -> TypeIntent {
    let event = KeyEvent::new(code, KeyModifiers::NONE);
    input
        .resolve(event, panel.context())
        .map_or(TypeIntent::Unhandled, |action| {
            panel.action(action, input.vim(), area)
        })
}

#[test]
fn three_independent_marks_resolve_once_with_tree_selections() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("disk");
    for folder in ["a", "b", "c"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    for name in [
        "a/one.aaa",
        "b/two.aaa",
        "a/one.bbb",
        "b/two.ccc",
        "c/three.ccc",
        "a/one.ddd",
        "a/one.eee",
        "c/three.eee",
        "c/standalone.zzz",
    ] {
        fs::write(root.join(name), name).unwrap();
    }
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let index = FileTypeIndex::new(&snapshot, snapshot.root().id, SuffixRules).unwrap();
    let mut panel = TypePanel::new(index, ByteMetric::Apparent);
    let mut input = Input::new(false);
    input.set_types_available(true);
    let area = Rect::new(0, 0, 40, 8);
    let id = |name: &str| {
        snapshot
            .entries()
            .find(|entry| entry.path.ends_with(name))
            .unwrap()
            .id
    };
    assert_eq!(
        input.resolve(
            KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
            Context::Map
        ),
        Some(Action::ToggleTypes)
    );
    press(&mut panel, &mut input, KeyCode::Char('s'), area);
    press(&mut panel, &mut input, KeyCode::Home, area);
    for (position, extension) in ["aaa", "ccc", "eee"].iter().enumerate() {
        if position > 0 {
            for _ in 0..2 {
                press(&mut panel, &mut input, KeyCode::Down, area);
            }
        }
        let key = key(&format!("sample.{extension}"));
        assert_eq!(panel.selected(), Some(&key));
        assert_eq!(
            press(&mut panel, &mut input, KeyCode::Char(' '), area),
            TypeIntent::ToggleMark(key)
        );
    }
    assert!(panel.highlighted(id("a/one.eee")));
    assert!(panel.highlighted(id("c")));
    assert!(!panel.highlighted(id("b")));
    assert!(matches!(
        press(&mut panel, &mut input, KeyCode::Enter, area),
        TypeIntent::RevealEntry(_)
    ));
    press(&mut panel, &mut input, KeyCode::Char('/'), area);
    assert!(panel.paste(".bbb"));
    press(&mut panel, &mut input, KeyCode::Enter, area);
    assert_eq!(panel.selected(), Some(&key("sample.bbb")));
    assert_eq!(panel.marked_keys().count(), 3);
    assert_eq!(
        press(&mut panel, &mut input, KeyCode::Delete, area),
        TypeIntent::ReviewCleanup
    );
    let tree = [id("a"), id("a/one.aaa"), id("c/standalone.zzz")];
    let reviewed = panel.review_selection(tree).unwrap();
    assert_eq!(reviewed.entries.len(), 8);
    assert!(tree.iter().all(|id| reviewed.entries.contains(id)));
    assert!(!reviewed.entries.contains(&id("a/one.bbb")));

    fs::write(root.join("b/later.aaa"), b"new member").unwrap();
    let current = NativeSnapshotProvider
        .scan(&root, Some(&snapshot), |_| ControlFlow::Continue(()))
        .unwrap();
    let later = current
        .entries()
        .find(|entry| entry.path.ends_with("b/later.aaa"))
        .unwrap()
        .id;
    panel.replace_index(
        FileTypeIndex::new(&current, current.root().id, SuffixRules).unwrap(),
        ByteMetric::Apparent,
    );
    assert!(!reviewed.entries.contains(&later));
    assert!(
        panel
            .review_selection(tree)
            .unwrap()
            .entries
            .contains(&later)
    );
    assert!(root.join("b/later.aaa").exists());
}

#[test]
fn nested_browse_marks_reappear_in_their_scope_and_resolve_again_after_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("disk");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("top.aaa"), b"top").unwrap();
    fs::write(root.join("nested/first.aaa"), b"first").unwrap();
    let provider = NativeSnapshotProvider;
    let snapshot = provider.open(&root).unwrap();
    let browse = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("nested"))
        .unwrap()
        .id;
    let panel_index =
        |snapshot: &Snapshot, browse| FileTypeIndex::new(snapshot, browse, SuffixRules).unwrap();
    let area = Rect::new(0, 0, 40, 8);
    let mut panel = TypePanel::new(
        panel_index(&snapshot, snapshot.root().id),
        ByteMetric::Apparent,
    );
    panel.action(Action::ToggleMark, false, area);
    let outer_review = panel.review_selection([]).unwrap();
    assert_eq!(outer_review.entries.len(), 2);

    panel.replace_index(panel_index(&snapshot, browse), ByteMetric::Apparent);
    assert!(panel.review_selection([]).is_none());
    panel.action(Action::ToggleMark, false, area);
    let first_review = panel.review_selection([]).unwrap();
    assert_eq!(first_review.scope.root, browse);
    assert_eq!(first_review.entries.len(), 1);
    panel.replace_index(
        panel_index(&snapshot, snapshot.root().id),
        ByteMetric::Apparent,
    );
    assert_eq!(panel.review_selection([]), Some(outer_review));

    fs::rename(root.join("nested/first.aaa"), root.join("nested/first.bbb")).unwrap();
    fs::write(root.join("nested/later.aaa"), b"seven!!").unwrap();
    let refreshed = provider
        .scan(&root, Some(&snapshot), |_| ControlFlow::Continue(()))
        .unwrap();
    panel.replace_index(panel_index(&refreshed, browse), ByteMetric::Apparent);
    let second_review = panel.review_selection([]).unwrap();
    assert_eq!(second_review.scope.root, browse);
    assert_eq!(second_review.entries.len(), 1);
    assert_ne!(second_review.entries, first_review.entries);
    let later = refreshed.entry(second_review.entries[0]).unwrap();
    assert!(later.path.ends_with("nested/later.aaa"));
    assert_eq!(
        panel.index().row(&key("later.aaa")).unwrap().sizes.apparent,
        Bytes::Known(7)
    );
}

#[test]
fn archive_member_groups_are_read_only() {
    let snapshot = open_archive(Path::new("tests/fixtures/archives/nested.zip"))
        .unwrap()
        .unwrap();
    let index = FileTypeIndex::new(&snapshot, snapshot.root().id, SuffixRules).unwrap();
    assert!(index.scope().read_only);
    assert!(!index.rows(ByteMetric::Apparent, TypeSort::Size).is_empty());
    let mut panel = TypePanel::new(index, ByteMetric::Apparent);
    let area = Rect::new(0, 0, 40, 8);
    assert_eq!(
        panel.action(Action::ToggleMark, false, area),
        TypeIntent::Unhandled
    );
    assert_eq!(
        panel.action(Action::ReviewCleanup, false, area),
        TypeIntent::Unhandled
    );
    assert!(panel.review_selection([EntryId(2)]).is_none());
}

#[test]
fn stale_members_reach_review_but_a_replaced_scope_does_not_rebind_marks() {
    use zdirstat::snapshot::ObjectId;

    let fixture = fixture::snapshot(Path::new("disk"));
    let scoped = |file| {
        Snapshot::new(
            fixture.root().id,
            fixture.entries().cloned().map(|mut entry| {
                if entry.id == fixture::ROOT {
                    entry.object = Some(ObjectId { volume: 1, file });
                } else if entry.id == fixture::OLD {
                    entry.stale = true;
                }
                entry
            }),
            fixture.times(),
            fixture.attribution(),
            fixture.issues().to_vec(),
        )
        .unwrap()
    };
    let snapshot = scoped(1);
    let mut panel = TypePanel::new(
        FileTypeIndex::new(&snapshot, fixture::ROOT, SuffixRules).unwrap(),
        ByteMetric::Apparent,
    );
    let area = Rect::new(0, 0, 40, 8);
    assert_eq!(panel.selected(), Some(&key("sample.dat")));
    panel.action(Action::ToggleMark, false, area);
    let selection = panel.review_selection([]).unwrap();
    assert!(selection.entries.contains(&fixture::OLD));
    assert!(snapshot.entry(fixture::OLD).unwrap().stale);

    let replaced = scoped(2);
    panel.replace_index(
        FileTypeIndex::new(&replaced, fixture::ROOT, SuffixRules).unwrap(),
        ByteMetric::Apparent,
    );
    assert!(panel.review_selection([]).is_none());
}

#[test]
fn identical_paths_with_unverified_scope_identity_do_not_retain_old_marks() {
    use zdirstat::snapshot::ObjectId;

    let fixture = fixture::snapshot(Path::new("disk"));
    // The observed paths, revision clock, and entry IDs agree in all cases.
    let snapshot = |source: bool, browse: bool| {
        Snapshot::new(
            fixture.root().id,
            fixture.entries().cloned().map(|mut entry| {
                let identity = |file| ObjectId { volume: 1, file };
                match entry.id {
                    fixture::ROOT => entry.object = source.then(|| identity(1)),
                    fixture::DOCS => entry.object = browse.then(|| identity(2)),
                    _ => {}
                }
                entry
            }),
            fixture.times(),
            fixture.attribution(),
            fixture.issues().to_vec(),
        )
        .unwrap()
    };
    let area = Rect::new(0, 0, 40, 8);
    for (old, new, retained) in [
        ((true, true), (true, true), true),
        ((false, true), (false, true), false),
        ((true, false), (true, false), false),
        ((true, true), (false, true), false),
        ((true, true), (true, false), false),
        ((false, false), (true, true), false),
    ] {
        let original = snapshot(old.0, old.1);
        let current = snapshot(new.0, new.1);
        let mut panel = TypePanel::new(
            FileTypeIndex::new(&original, fixture::DOCS, SuffixRules).unwrap(),
            ByteMetric::Apparent,
        );
        panel.action(Action::ToggleMark, false, area);
        assert!(panel.review_selection([]).is_some());
        panel.replace_index(
            FileTypeIndex::new(&current, fixture::DOCS, SuffixRules).unwrap(),
            ByteMetric::Apparent,
        );
        assert_eq!(
            panel.review_selection([]).is_some(),
            retained,
            "{old:?} to {new:?}"
        );
    }
}

#[test]
fn keyboard_navigation_and_painting_use_existing_bindings_and_focus_styles() {
    let snapshot = fixture::snapshot(Path::new("disk"));
    let types = FileTypeIndex::new(&snapshot, fixture::ROOT, SuffixRules).unwrap();
    let mut panel = TypePanel::new(types, ByteMetric::Allocated);
    let mut input = Input::new(true);
    let area = Rect::new(0, 0, 39, 9);
    press(&mut panel, &mut input, KeyCode::Char('j'), area);
    let second = panel.selected().cloned();
    press(&mut panel, &mut input, KeyCode::Up, area);
    press(&mut panel, &mut input, KeyCode::Down, area);
    assert_eq!(panel.selected(), second.as_ref());
    press(&mut panel, &mut input, KeyCode::Char('G'), area);
    press(&mut panel, &mut input, KeyCode::Char('g'), area);
    let result = press(&mut panel, &mut input, KeyCode::Char('g'), area);
    assert!(matches!(result, TypeIntent::HighlightType(_)));
    press(&mut panel, &mut input, KeyCode::Char(' '), area);

    for (width, height) in [(120, 40), (80, 24), (40, 12)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let pane = Rect::new(0, 0, if width == 120 { 39 } else { width }, height / 3);
        terminal
            .draw(|frame| {
                panel.draw(
                    frame,
                    pane,
                    TypePaint {
                        focused: true,
                        glyphs: Glyphs::Ascii,
                        nerd_font: true,
                        panel: Style::new(),
                        focus: Style::new(),
                    },
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            text.contains("> File types | Allocated | partial"),
            "{width}x{height}: {text}"
        );
        assert!(text.contains(">*"), "{width}x{height}: {text}");
        assert!(text.contains("B+"), "{width}x{height}: {text}");
        assert!(buffer.content().iter().all(|cell| cell.symbol().is_ascii()));
    }
    press(&mut panel, &mut input, KeyCode::Char('/'), area);
    assert_eq!(panel.context(), Context::Editor(Mode::Normal));
    press(&mut panel, &mut input, KeyCode::Char('i'), area);
    assert_eq!(panel.context(), Context::Editor(Mode::Insert));
    panel.paste("? application/pdf");
    assert_eq!(
        press(&mut panel, &mut input, KeyCode::F(3), area),
        TypeIntent::Unhandled
    );
    press(&mut panel, &mut input, KeyCode::Esc, area);
    press(&mut panel, &mut input, KeyCode::Esc, area);
    assert_eq!(panel.context(), Context::Types);
    assert_eq!(panel.marked_keys().count(), 1);

    press(&mut panel, &mut input, KeyCode::Char('/'), area);
    panel.paste("text/plain");
    press(&mut panel, &mut input, KeyCode::Enter, area);
    assert_eq!(panel.selected(), Some(&key("sample.txt")));
    assert_eq!(panel.marked_keys().count(), 1);
    press(&mut panel, &mut input, KeyCode::Char('c'), area);
    assert_eq!(panel.selected(), Some(&key("sample.dat")));
}
