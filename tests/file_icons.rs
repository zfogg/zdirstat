use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use zdirstat::{
    file_type::{EntryIcon, ProbePolicy, resolve_entry},
    index::Revision,
    map::Glyphs,
    snapshot::{
        ByteAttribution, ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
        Snapshot, SnapshotTimes,
    },
    tui::tree::{
        Expansion, TreeAction, TreeState, TreeWidget,
        remote::{DirectoryResult, RemoteTree, RemoteTreeWidget},
    },
};

#[test]
fn curated_basenames_and_compound_suffixes_resolve_without_probing() {
    let basenames = [
        ("Makefile", EntryIcon::Code),
        ("repo/src/MAKEFILE", EntryIcon::Code),
        ("Cargo.toml", EntryIcon::Config),
        ("workspace/cargo.toml", EntryIcon::Config),
        ("Dockerfile", EntryIcon::Config),
        ("deploy/DOCKERFILE", EntryIcon::Config),
        (".gitignore", EntryIcon::Config),
        (".env", EntryIcon::Config),
        (".ENV.LOCAL", EntryIcon::Config),
        ("README.md", EntryIcon::Text),
        ("docs/readme.md", EntryIcon::Text),
        ("LICENSE", EntryIcon::Text),
        ("LICENSE.md", EntryIcon::Text),
    ];

    for (path, expected_icon) in basenames {
        let resolved = resolve_entry(Path::new(path), EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(resolved.icon, expected_icon, "{path}");
        assert!(
            resolved.name.is_some_and(|name| !name.is_empty()),
            "{path} should have a non-empty English name"
        );
        assert!(!resolved.probed, "{path}");
    }

    let compound_suffixes = [
        ("release.tar.gz", EntryIcon::Archive, "tar.gz"),
        ("backup.TAR.GZ", EntryIcon::Archive, "tar.gz"),
        ("archive.tar.zst", EntryIcon::Archive, "tar.zst"),
        ("archive.TAR.ZST", EntryIcon::Archive, "tar.zst"),
        ("types.d.ts", EntryIcon::Code, "d.ts"),
        ("types.D.TS", EntryIcon::Code, "d.ts"),
        ("template.c.j2", EntryIcon::Code, "c.j2"),
        ("template.C.J2", EntryIcon::Code, "c.j2"),
    ];

    for (path, expected_icon, expected_ext) in compound_suffixes {
        let resolved = resolve_entry(Path::new(path), EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(resolved.icon, expected_icon, "{path}");
        assert_eq!(resolved.extension, Some(expected_ext), "{path}");
        assert!(
            resolved.name.is_some_and(|name| !name.is_empty()),
            "{path} should have a non-empty English name"
        );
        assert!(!resolved.probed, "{path}");
    }

    // A leading dot with no stem must not trigger a compound suffix match.
    let dotfile = resolve_entry(Path::new(".d.ts"), EntryKind::File, ProbePolicy::NameOnly);
    assert_eq!(dotfile.icon, EntryIcon::Code);
    assert_eq!(dotfile.extension, Some("ts"));
    assert!(!dotfile.probed);
}

#[test]
fn major_file_categories_resolve_with_icon_and_english_name() {
    let categories = [
        ("src/main.rs", EntryIcon::Code, "📜"),
        ("src/index.tsx", EntryIcon::Code, "📜"),
        ("settings.toml", EntryIcon::Config, "🔧"),
        ("deploy.yaml", EntryIcon::Config, "🔧"),
        ("notes.md", EntryIcon::Text, "📝"),
        ("journal.txt", EntryIcon::Text, "📝"),
        ("report.pdf", EntryIcon::Document, "📑"),
        ("proposal.docx", EntryIcon::Document, "📑"),
        ("budget.xlsx", EntryIcon::Spreadsheet, "📊"),
        ("metrics.csv", EntryIcon::Spreadsheet, "📊"),
        ("bundle.zip", EntryIcon::Archive, "📦"),
        ("package.7z", EntryIcon::Archive, "📦"),
        ("logo.png", EntryIcon::Image, "📷"),
        ("vector.svg", EntryIcon::Image, "📷"),
        ("track.flac", EntryIcon::Audio, "🎵"),
        ("podcast.mp3", EntryIcon::Audio, "🎵"),
        ("demo.mp4", EntryIcon::Video, "🎬"),
        ("capture.mkv", EntryIcon::Video, "🎬"),
        ("plugin.wasm", EntryIcon::Executable, "⚡"),
        ("libdemo.so", EntryIcon::Executable, "⚡"),
        ("state.sqlite3", EntryIcon::Database, "💾"),
        ("schema.sql", EntryIcon::Database, "💾"),
        ("MIGRATION.SQL", EntryIcon::Database, "💾"),
        ("events.parquet", EntryIcon::Database, "💾"),
        ("inter.woff2", EntryIcon::Font, "🔤"),
        ("mono.ttf", EntryIcon::Font, "🔤"),
        ("server.pem", EntryIcon::Key, "🔒"),
        ("signing.gpg", EntryIcon::Key, "🔒"),
        ("installer.iso", EntryIcon::Disk, "💿"),
        ("rootfs.qcow2", EntryIcon::Disk, "💿"),
    ];

    for (path, expected_icon, expected_utf8) in categories {
        let resolved = resolve_entry(Path::new(path), EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(resolved.icon, expected_icon, "{path}");
        assert_eq!(resolved.icon.utf8(), expected_utf8, "{path}");
        assert!(resolved.icon.ascii_tag().is_ascii(), "{path}");
        assert!(
            resolved.name.is_some_and(|name| !name.is_empty()),
            "{path} must provide a non-empty English name"
        );
        assert!(!resolved.probed, "{path}");
    }
}

#[test]
fn mime_guess_fallback_classifies_uncurated_extensions() {
    let cases = [
        (
            "animation.apng",
            EntryIcon::Image,
            Some("image/apng"),
            Some("Animated Portable Network Graphics"),
        ),
        ("voice.weba", EntryIcon::Audio, Some("audio/webm"), None),
        ("mobile.3g2", EntryIcon::Video, Some("video/3gpp2"), None),
        ("rich.rtx", EntryIcon::Text, Some("text/richtext"), None),
        (
            "page.xhtml",
            EntryIcon::Code,
            Some("application/xhtml+xml"),
            None,
        ),
        (
            "feed.atom",
            EntryIcon::Config,
            Some("application/atom+xml"),
            None,
        ),
    ];

    for (filename, expected_icon, expected_mime, expected_name) in cases {
        let resolved = resolve_entry(Path::new(filename), EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(resolved.icon, expected_icon, "{filename}");
        assert_eq!(resolved.mime, expected_mime, "{filename}");
        if let Some(name) = expected_name {
            assert_eq!(resolved.name, Some(name), "{filename}");
        }
        assert!(!resolved.probed, "{filename}");
    }
}

#[test]
fn non_file_entry_kinds_never_do_io_even_on_nonexistent_paths() {
    let missing = Path::new("/nonexistent/zdirstat/icon-tests/ghost.png");
    let cases = [
        (EntryKind::Directory, EntryIcon::Directory, "Directory"),
        (EntryKind::Symlink, EntryIcon::Symlink, "Symbolic link"),
        (EntryKind::Other, EntryIcon::Special, "Special file"),
    ];

    for (kind, expected_icon, expected_name) in cases {
        for policy in [ProbePolicy::NameOnly, ProbePolicy::ProbeUnknownLocal] {
            let resolved = resolve_entry(missing, kind, policy);
            assert_eq!(resolved.icon, expected_icon, "{kind:?} {policy:?}");
            assert_eq!(resolved.name, Some(expected_name), "{kind:?} {policy:?}");
            assert_eq!(resolved.mime, None, "{kind:?} {policy:?}");
            assert_eq!(resolved.extension, None, "{kind:?} {policy:?}");
            assert!(!resolved.probed, "{kind:?} {policy:?}");
        }
    }
}

#[test]
fn magic_byte_probing_detects_extensionless_formats_and_respects_policy() {
    let temp = tempfile::tempdir().unwrap();

    let mut elf_header = [0u8; 64];
    elf_header[..4].copy_from_slice(b"\x7fELF");
    elf_header[4] = 2; // 64-bit
    elf_header[5] = 1; // little-endian
    elf_header[6] = 1; // ELF version 1

    let mut sqlite_header = [0u8; 100];
    sqlite_header[..16].copy_from_slice(b"SQLite format 3\0");

    let binary_blob: [u8; 64] = std::array::from_fn(|i| match i {
        0 => 0x00,
        1 => 0x9f,
        2 => 0x01,
        3 => 0xfe,
        _ => ((i as u8).wrapping_mul(37)) ^ 0xa5,
    });

    let samples: [(&str, &[u8], EntryIcon, &str); 12] = [
        (
            "magic_png",
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00",
            EntryIcon::Image,
            "Portable Network Graphics",
        ),
        (
            "magic_jpeg",
            b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9",
            EntryIcon::Image,
            "Joint Photographic Experts Group",
        ),
        (
            "magic_zip",
            b"PK\x03\x04\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00a\
              PK\x01\x02\x14\x00\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00a\
              PK\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00\x2f\x00\x00\x00\x1f\x00\x00\x00\x00\x00",
            EntryIcon::Archive,
            "ZIP",
        ),
        (
            "magic_gzip",
            b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00",
            EntryIcon::Archive,
            "gzip",
        ),
        (
            "magic_pdf",
            b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n",
            EntryIcon::Document,
            "Portable Document Format",
        ),
        (
            "magic_elf",
            &elf_header,
            EntryIcon::Executable,
            "Executable and Linkable Format",
        ),
        ("magic_sqlite", &sqlite_header, EntryIcon::Database, "SQLite 3"),
        (
            "magic_python",
            b"#!/usr/bin/env python3\nprint('hello')\n",
            EntryIcon::Code,
            "Python Script",
        ),
        (
            "magic_sh",
            b"#!/bin/sh\necho hello\n",
            EntryIcon::Code,
            "Shell Script",
        ),
        (
            "magic_text",
            b"Plain UTF-8 prose with unicode: caf\xc3\xa9.\n",
            EntryIcon::Text,
            "Plain Text",
        ),
        ("magic_empty", b"", EntryIcon::File, "Empty"),
        (
            "magic_binary",
            &binary_blob,
            EntryIcon::File,
            "Arbitrary Binary Data",
        ),
    ];

    for (filename, bytes, expected_icon, expected_name) in samples {
        let path = temp.path().join(filename);
        fs::write(&path, bytes).unwrap();

        let name_only = resolve_entry(&path, EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(name_only.icon, EntryIcon::File, "{filename} NameOnly");
        assert!(!name_only.probed, "{filename} NameOnly");
        assert_eq!(name_only.name, None, "{filename} NameOnly");

        let probed = resolve_entry(&path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert!(probed.probed, "{filename} ProbeUnknownLocal");
        assert_eq!(probed.icon, expected_icon, "{filename} ProbeUnknownLocal");
        assert_eq!(
            probed.name,
            Some(expected_name),
            "{filename} ProbeUnknownLocal"
        );
    }

    // Known extensions must not perform magic-byte probing even under ProbeUnknownLocal.
    let rust_file = temp.path().join("app.rs");
    fs::write(&rust_file, b"\x89PNG\r\n\x1a\nnot actually rust").unwrap();
    let resolved_rs = resolve_entry(&rust_file, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert_eq!(resolved_rs.icon, EntryIcon::Code);
    assert_eq!(resolved_rs.name, Some("Rust source"));
    assert!(!resolved_rs.probed);

    // Missing local files degrade gracefully without panicking.
    let missing = temp.path().join("vanished_before_probe");
    let resolved_missing = resolve_entry(&missing, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert_eq!(resolved_missing.icon, EntryIcon::File);
    assert_eq!(resolved_missing.name, None);
    assert!(!resolved_missing.probed);
}

#[cfg(unix)]
#[test]
fn unix_non_utf8_names_and_symlinks_are_handled_safely() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();

    // Non-UTF-8 stem with known ASCII extensions resolves via NameOnly without panicking.
    let non_utf8_rs = Path::new(OsStr::from_bytes(b"module\xff.rs"));
    let resolved_rs = resolve_entry(non_utf8_rs, EntryKind::File, ProbePolicy::NameOnly);
    assert_eq!(resolved_rs.icon, EntryIcon::Code);
    assert!(!resolved_rs.probed);

    let non_utf8_tar = Path::new(OsStr::from_bytes(b"backup\xfe.TAR.GZ"));
    let resolved_tar = resolve_entry(non_utf8_tar, EntryKind::File, ProbePolicy::NameOnly);
    assert_eq!(resolved_tar.icon, EntryIcon::Archive);
    assert_eq!(resolved_tar.extension, Some("tar.gz"));
    assert!(!resolved_tar.probed);

    // Non-UTF-8 extension does not panic and falls through to magic-byte probing locally.
    let png_target = temp.path().join(OsStr::from_bytes(b"raw_image.\xffbin"));
    fs::write(&png_target, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
    let probed_non_utf8 =
        resolve_entry(&png_target, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_non_utf8.probed);
    assert_eq!(probed_non_utf8.icon, EntryIcon::Image);
    assert_eq!(probed_non_utf8.name, Some("Portable Network Graphics"));

    // Symlink pointing to a PNG must NEVER be followed or probed.
    let link_path = temp.path().join("symlink_to_png");
    symlink(&png_target, &link_path).unwrap();

    let resolved_link = resolve_entry(
        &link_path,
        EntryKind::Symlink,
        ProbePolicy::ProbeUnknownLocal,
    );
    assert_eq!(resolved_link.icon, EntryIcon::Symlink);
    assert_eq!(resolved_link.name, Some("Symbolic link"));
    assert!(!resolved_link.probed);

    // Even if a caller passes EntryKind::File (TOCTOU symlink replacement), O_NOFOLLOW blocks probing.
    let resolved_toctou =
        resolve_entry(&link_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert_eq!(resolved_toctou.icon, EntryIcon::File);
    assert!(!resolved_toctou.probed);
}

#[cfg(windows)]
#[test]
fn windows_symlinks_are_never_followed_or_probed() {
    use std::io;
    use std::os::windows::fs::symlink_file;

    let temp = tempfile::tempdir().unwrap();
    let png_target = temp.path().join("raw_image_no_ext");
    fs::write(&png_target, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();

    let link_path = temp.path().join("symlink_to_png");
    match symlink_file(&png_target, &link_path) {
        Ok(()) => {}
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314) =>
        {
            eprintln!("symlink creation unavailable: {error}");
            return;
        }
        Err(error) => panic!("could not create a file symlink: {error}"),
    }

    let resolved_link = resolve_entry(
        &link_path,
        EntryKind::Symlink,
        ProbePolicy::ProbeUnknownLocal,
    );
    assert_eq!(resolved_link.icon, EntryIcon::Symlink);
    assert_eq!(resolved_link.name, Some("Symbolic link"));
    assert!(!resolved_link.probed);

    // Even if a caller passes EntryKind::File (TOCTOU symlink replacement),
    // symlink_metadata + FILE_FLAG_OPEN_REPARSE_POINT prevent following/probing.
    let resolved_toctou =
        resolve_entry(&link_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert_eq!(resolved_toctou.icon, EntryIcon::File);
    assert!(!resolved_toctou.probed);
}

struct TreeIconFixture {
    snapshot: Snapshot,
    reference: SystemTime,
    expanded_dir: EntryId,
}

fn tree_icon_fixture() -> TreeIconFixture {
    let reference = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let root_path = PathBuf::from("project");
    let expanded_dir_path = root_path.join("src");
    let collapsed_dir_path = root_path.join("assets");

    let make_entry = |id: u64, parent: Option<u64>, path: PathBuf, kind: EntryKind, size: u64| {
        let bytes = ByteSizes {
            apparent: Bytes::Known(size),
            allocated: Bytes::Known(size),
        };
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path,
            kind,
            object: None,
            observed_bytes: bytes,
            subtree_bytes: bytes,
            descendants: Counts::default(),
            observed_at: Some(reference - Duration::from_secs(5)),
            modified_at: Some(reference - Duration::from_secs(3600)),
            created_at: Some(reference - Duration::from_secs(7200)),
            coverage: Coverage::Complete,
            stale: false,
        }
    };

    let entries = vec![
        Entry {
            descendants: Counts {
                files: 7,
                directories: 2,
            },
            ..make_entry(1, None, root_path.clone(), EntryKind::Directory, 10_000)
        },
        Entry {
            descendants: Counts {
                files: 1,
                directories: 0,
            },
            ..make_entry(
                2,
                Some(1),
                expanded_dir_path.clone(),
                EntryKind::Directory,
                4_096,
            )
        },
        make_entry(
            3,
            Some(2),
            expanded_dir_path.join("lib.rs"),
            EntryKind::File,
            4_096,
        ),
        Entry {
            descendants: Counts {
                files: 1,
                directories: 0,
            },
            ..make_entry(
                4,
                Some(1),
                collapsed_dir_path.clone(),
                EntryKind::Directory,
                3_072,
            )
        },
        make_entry(
            5,
            Some(4),
            collapsed_dir_path.join("hidden.txt"),
            EntryKind::File,
            3_072,
        ),
        make_entry(
            6,
            Some(1),
            root_path.join("logo.png"),
            EntryKind::File,
            2_048,
        ),
        make_entry(
            7,
            Some(1),
            root_path.join("release.tar.gz"),
            EntryKind::File,
            1_024,
        ),
        make_entry(8, Some(1), root_path.join("notes.md"), EntryKind::File, 512),
        make_entry(
            9,
            Some(1),
            root_path.join("latest-link"),
            EntryKind::Symlink,
            256,
        ),
        make_entry(
            10,
            Some(1),
            root_path.join("opaque_blob"),
            EntryKind::File,
            128,
        ),
    ];

    let snapshot = Snapshot::new(
        EntryId(1),
        entries,
        SnapshotTimes {
            started_at: reference - Duration::from_secs(10),
            finished_at: reference,
            reference_at: reference,
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .unwrap();

    TreeIconFixture {
        snapshot,
        reference,
        expanded_dir: EntryId(2),
    }
}

fn buffer_lines(buf: &Buffer, area: Rect) -> Vec<String> {
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

fn assert_utf8_tree_icons(lines: &[String], label: &str) {
    let expected = [
        ("project", "📂"),
        ("src", "📂"),
        ("lib.rs", "📜"),
        ("assets", "📁"),
        ("logo.png", "📷"),
        ("release.tar.gz", "📦"),
        ("notes.md", "📝"),
        ("latest-link", "🔗"),
        ("opaque_blob", "📄"),
    ];

    for (name, icon) in expected {
        let row = lines
            .iter()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| {
                panic!(
                    "{label}: missing row for {name:?} in:\n{}",
                    lines.join("\n")
                )
            });
        assert!(
            row.contains(icon),
            "{label}: expected {name:?} row to contain {icon:?}, got: {row:?}"
        );
    }
    assert!(
        !lines.iter().any(|line| line.contains("hidden.txt")),
        "{label}: collapsed directory child should not be rendered"
    );
}

fn assert_ascii_tree_icons(buf: &Buffer, lines: &[String], label: &str) {
    assert!(
        buf.content().iter().all(|cell| cell.symbol().is_ascii()),
        "{label}: ASCII rendering leaked non-ASCII symbols:\n{}",
        lines.join("\n")
    );

    for dir_name in ["project", "src", "assets"] {
        let row = lines
            .iter()
            .find(|line| line.contains(dir_name))
            .unwrap_or_else(|| panic!("{label}: missing dir row for {dir_name:?}"));
        assert!(
            row.contains("[D]"),
            "{label}: expected dir {dir_name:?} to show [D], got: {row:?}"
        );
    }

    for file_name in [
        "lib.rs",
        "logo.png",
        "release.tar.gz",
        "notes.md",
        "latest-link",
        "opaque_blob",
    ] {
        let row = lines
            .iter()
            .find(|line| line.contains(file_name))
            .unwrap_or_else(|| panic!("{label}: missing file row for {file_name:?}"));
        assert!(
            !row.contains("[D]"),
            "{label}: non-dir {file_name:?} should not show [D], got: {row:?}"
        );
        assert!(
            row.is_ascii(),
            "{label}: non-dir {file_name:?} row must be pure ASCII, got: {row:?}"
        );
    }
}

#[test]
fn tui_tree_and_remote_tree_widgets_render_utf8_icons_and_pure_ascii_parity() {
    let fixture = tree_icon_fixture();
    let area = Rect::new(0, 0, 90, 14);

    // 1. Local TreeWidget
    let mut local_tree = TreeState::new(
        &fixture.snapshot,
        fixture.snapshot.root().id,
        ByteMetric::Allocated,
    );
    local_tree
        .action(
            &fixture.snapshot,
            TreeAction::Reveal(fixture.expanded_dir),
            12,
        )
        .unwrap();
    local_tree
        .action(
            &fixture.snapshot,
            TreeAction::SetExpanded(Expansion::Expand),
            12,
        )
        .unwrap();

    for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
        let mut buf = Buffer::empty(area);
        let widget = TreeWidget {
            state: &local_tree,
            snapshot: &fixture.snapshot,
            glyphs,
            focused: true,
            base: Style::default(),
            focus: Style::default(),
            marked: &|_| false,
            highlighted: &|_| false,
        };
        widget.render_at(area, &mut buf, fixture.reference);
        let lines = buffer_lines(&buf, area);
        match glyphs {
            Glyphs::Utf8 => assert_utf8_tree_icons(&lines, "TreeWidget(Utf8)"),
            Glyphs::Ascii => assert_ascii_tree_icons(&buf, &lines, "TreeWidget(Ascii)"),
        }
    }

    // 2. RemoteTreeWidget populated from the same snapshot entries
    let root = fixture.snapshot.root().clone();
    let root_children: Vec<Entry> = fixture
        .snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    let src_dir = fixture
        .snapshot
        .entry(fixture.expanded_dir)
        .unwrap()
        .clone();
    let src_children: Vec<Entry> = fixture
        .snapshot
        .entries()
        .filter(|entry| entry.parent == Some(src_dir.id))
        .cloned()
        .collect();

    let mut remote_tree = RemoteTree::new(root.clone(), Revision(1), ByteMetric::Allocated);
    let root_req = remote_tree.pending_requests().pop().unwrap();
    remote_tree
        .accept_page(
            &root_req,
            DirectoryResult {
                revision: Revision(1),
                directory: root,
                total: root_children.len() as u64,
                children: root_children,
                previous: None,
                next: None,
            },
        )
        .unwrap();

    remote_tree.action(TreeAction::Reveal(src_dir.id), 12);
    remote_tree.action(TreeAction::SetExpanded(Expansion::Expand), 12);
    let src_req = remote_tree.pending_requests().pop().unwrap();
    remote_tree
        .accept_page(
            &src_req,
            DirectoryResult {
                revision: Revision(1),
                directory: src_dir,
                total: src_children.len() as u64,
                children: src_children,
                previous: None,
                next: None,
            },
        )
        .unwrap();

    for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
        let mut buf = Buffer::empty(area);
        let widget = RemoteTreeWidget {
            state: &remote_tree,
            glyphs,
            focused: true,
            base: Style::default(),
            focus: Style::default(),
            marked: &|_| false,
            highlighted: &|_| false,
        };
        widget.render_at(area, &mut buf, fixture.reference);
        let lines = buffer_lines(&buf, area);
        match glyphs {
            Glyphs::Utf8 => assert_utf8_tree_icons(&lines, "RemoteTreeWidget(Utf8)"),
            Glyphs::Ascii => assert_ascii_tree_icons(&buf, &lines, "RemoteTreeWidget(Ascii)"),
        }
    }
}
