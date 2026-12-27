use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use zdirstat::{
    file_type::{
        EntryIcon, FileIcon, FileTypeIndex, IconColor, IconStyle, ProbePolicy, ResolvedNerdIcon,
        SuffixRules, nerd_for_extension, resolve_entry, resolve_nerd_icon,
    },
    index::Revision,
    map::{Glyphs, StyleRole},
    palette::{ColorDepth, TerminalPalette, Theme},
    snapshot::{
        ByteAttribution, ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
        Snapshot, SnapshotTimes,
    },
    tui::{
        MapApp, Options, TerminalMapSource,
        tree::{
            Expansion, TreeAction, TreeState, TreeWidget,
            remote::{DirectoryResult, RemoteTree, RemoteTreeWidget},
        },
        types::{TypePaint, TypePanel},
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
    // Filesystems enforcing UTF-8 filenames (e.g. macOS APFS) reject invalid bytes with EILSEQ.
    let png_target = temp.path().join(OsStr::from_bytes(b"raw_image.\xffbin"));
    let symlink_target = match fs::write(&png_target, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR") {
        Ok(()) => {
            let probed_non_utf8 =
                resolve_entry(&png_target, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
            assert!(probed_non_utf8.probed);
            assert_eq!(probed_non_utf8.icon, EntryIcon::Image);
            assert_eq!(probed_non_utf8.name, Some("Portable Network Graphics"));
            png_target
        }
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
            let fallback = temp.path().join("raw_image_utf8_fallback");
            fs::write(&fallback, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
            fallback
        }
        Err(error) => panic!("failed to create non-UTF-8 test file: {error}"),
    };

    // Symlink pointing to a PNG must NEVER be followed or probed.
    let link_path = temp.path().join("symlink_to_png");
    symlink(&symlink_target, &link_path).unwrap();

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
            let in_windows_ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
                && std::env::var("RUNNER_OS").as_deref() == Ok("Windows");
            if in_windows_ci {
                panic!("expected symlink creation on elevated Windows CI runner, got: {error}");
            }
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

/// Build a valid stored-entry ZIP archive whose payload exceeds `payload_len` bytes,
/// pushing the End of Central Directory record well past the 8 KiB prefix window.
fn build_stored_zip(entry_name: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 256);
    let local_offset = 0u32;
    let size = payload.len() as u32;
    let name_len = entry_name.len() as u16;

    // Local file header
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0u16.to_le_bytes()); // flags
    out.extend_from_slice(&0u16.to_le_bytes()); // method: store
    out.extend_from_slice(&0u16.to_le_bytes()); // mod time
    out.extend_from_slice(&0u16.to_le_bytes()); // mod date
    out.extend_from_slice(&0u32.to_le_bytes()); // crc32
    out.extend_from_slice(&size.to_le_bytes()); // compressed size
    out.extend_from_slice(&size.to_le_bytes()); // uncompressed size
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra len
    out.extend_from_slice(entry_name);
    out.extend_from_slice(payload);

    // Central directory header
    let cd_offset = out.len() as u32;
    out.extend_from_slice(b"PK\x01\x02");
    out.extend_from_slice(&20u16.to_le_bytes()); // version made by
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0u16.to_le_bytes()); // flags
    out.extend_from_slice(&0u16.to_le_bytes()); // method
    out.extend_from_slice(&0u16.to_le_bytes()); // mod time
    out.extend_from_slice(&0u16.to_le_bytes()); // mod date
    out.extend_from_slice(&0u32.to_le_bytes()); // crc32
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra len
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out.extend_from_slice(&0u16.to_le_bytes()); // disk start
    out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
    out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
    out.extend_from_slice(&local_offset.to_le_bytes());
    out.extend_from_slice(entry_name);
    let cd_size = (out.len() as u32) - cd_offset;

    // End of central directory record
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&1u16.to_le_bytes()); // entries on disk
    out.extend_from_slice(&1u16.to_le_bytes()); // total entries
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

fn encode_syncsafe_u28(size: u32) -> [u8; 4] {
    [
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ]
}

#[test]
fn deep_container_and_large_utf8_probing_work_past_8kib_prefix() {
    let temp = tempfile::tempdir().unwrap();

    // 1. > 8 KiB (and > 64 KiB!) extensionless ZIP archive proves EOCD seek works.
    for (name, payload_len) in [("large_zip_16k", 16 * 1024), ("large_zip_96k", 96 * 1024)] {
        let zip_path = temp.path().join(name);
        let zip_bytes = build_stored_zip(b"payload.bin", &vec![0x5a; payload_len]);
        fs::write(&zip_path, &zip_bytes).unwrap();

        let probed = resolve_entry(&zip_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert!(probed.probed, "{name}");
        assert_eq!(probed.icon, EntryIcon::Archive, "{name}");
        assert_eq!(probed.name, Some("ZIP"), "{name}");
        assert_eq!(probed.extension, Some("zip"), "{name}");
    }

    // 2. > 8 KiB extensionless MP3 with a 16 KiB ID3v2 tag (e.g. embedded album art).
    let id3_tag_size: u32 = 16 * 1024;
    let mut mp3_bytes = Vec::with_capacity(10 + id3_tag_size as usize + 32);
    mp3_bytes.extend_from_slice(b"ID3");
    mp3_bytes.extend_from_slice(&[3, 0, 0]); // v2.3.0, no flags
    mp3_bytes.extend_from_slice(&encode_syncsafe_u28(id3_tag_size));
    mp3_bytes.resize(10 + id3_tag_size as usize, 0u8);
    mp3_bytes.extend_from_slice(b"\xff\xfb\x90\x00");
    mp3_bytes.resize(10 + id3_tag_size as usize + 32, 0u8);
    let mp3_path = temp.path().join("extensionless_id3_mp3");
    fs::write(&mp3_path, &mp3_bytes).unwrap();
    let probed_mp3 = resolve_entry(&mp3_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_mp3.probed);
    assert_eq!(probed_mp3.icon, EntryIcon::Audio);
    assert_eq!(probed_mp3.extension, Some("mp3"));

    // 2b. Standalone ID3v2 tag with non-MP3 payload still maps to EntryIcon::Audio.
    let mut id3_only = Vec::with_capacity(10 + id3_tag_size as usize + 16);
    id3_only.extend_from_slice(b"ID3");
    id3_only.extend_from_slice(&[3, 0, 0]);
    id3_only.extend_from_slice(&encode_syncsafe_u28(id3_tag_size));
    id3_only.resize(10 + id3_tag_size as usize, 0u8);
    id3_only.extend_from_slice(&[0x01; 16]);
    let id3_path = temp.path().join("extensionless_id3_only");
    fs::write(&id3_path, &id3_only).unwrap();
    let probed_id3 = resolve_entry(&id3_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_id3.probed);
    assert_eq!(probed_id3.icon, EntryIcon::Audio);

    // 3. > 8 KiB and > 64 KiB single-line multi-byte UTF-8 text straddling 8192 and 65536.
    for (name, target_boundary) in [
        ("utf8_straddle_8k", 8192usize),
        ("utf8_straddle_64k", 65_536usize),
    ] {
        // Place a 3-byte CJK char ('中') so its bytes span across `target_boundary`.
        let mut text = vec![b'a'; target_boundary - 1];
        text.extend_from_slice("中".as_bytes());
        text.extend_from_slice("🦀 trailing UTF-8 prose\n".as_bytes());
        let utf8_path = temp.path().join(name);
        fs::write(&utf8_path, &text).unwrap();

        let probed_text =
            resolve_entry(&utf8_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert!(probed_text.probed, "{name}");
        assert_eq!(probed_text.icon, EntryIcon::Text, "{name}");
        assert_eq!(probed_text.name, Some("Plain Text"), "{name}");
    }

    // 4. Huge (> 128 KiB) extensionless PDF hits read budget and falls back cleanly to PDF,
    //    while a huge binary blob stays ArbitraryBinaryData (never falsely PlainText).
    let mut big_pdf = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    big_pdf.resize(200 * 1024, b' ');
    let pdf_path = temp.path().join("large_extensionless_pdf");
    fs::write(&pdf_path, &big_pdf).unwrap();
    let probed_pdf = resolve_entry(&pdf_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_pdf.probed);
    assert_eq!(probed_pdf.icon, EntryIcon::Document);
    assert_eq!(probed_pdf.name, Some("Portable Document Format"));

    let big_bin = vec![0x00u8; 200 * 1024];
    let bin_path = temp.path().join("large_extensionless_bin");
    fs::write(&bin_path, &big_bin).unwrap();
    let probed_bin = resolve_entry(&bin_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_bin.probed);
    assert_eq!(probed_bin.icon, EntryIcon::File);
    assert_eq!(probed_bin.name, Some("Arbitrary Binary Data"));
}

#[test]
fn colliding_mime_extensions_do_not_fabricate_wrong_format_names() {
    // `.spx` (audio/ogg) and `.vcs` (text/calendar) share MIME types with multiple
    // file-format variants; neither may report an unrelated format name or extension.
    let spx = resolve_entry(
        Path::new("speech.spx"),
        EntryKind::File,
        ProbePolicy::NameOnly,
    );
    assert_eq!(spx.icon, EntryIcon::Audio);
    assert_eq!(spx.mime, Some("audio/ogg"));
    assert_ne!(spx.name, Some("Ogg FLAC"));
    assert_ne!(spx.extension, Some("oga"));
    if let Some(ext) = spx.extension {
        assert_eq!(ext, "spx");
    }

    let vcs = resolve_entry(
        Path::new("meeting.vcs"),
        EntryKind::File,
        ProbePolicy::NameOnly,
    );
    assert_eq!(vcs.icon, EntryIcon::Text);
    assert_eq!(vcs.mime, Some("text/plain"));
    assert_ne!(vcs.name, Some("iCalendar"));
    assert_ne!(vcs.extension, Some("ics"));
    assert_eq!(vcs.name, Some("Plain Text"));

    let ifb = resolve_entry(
        Path::new("freebusy.ifb"),
        EntryKind::File,
        ProbePolicy::NameOnly,
    );
    assert_eq!(ifb.icon, EntryIcon::Text);
    assert_eq!(ifb.mime, Some("text/calendar"));
    assert_eq!(ifb.name, None);
    assert_eq!(ifb.extension, None);

    // `.mp4v` (`video/mp4`) and `.mp4a` (`audio/mp4`) collide with multiple formats
    // and have no exact extension match, so name/extension remain `None`.
    let mp4v = resolve_entry(
        Path::new("clip.mp4v"),
        EntryKind::File,
        ProbePolicy::NameOnly,
    );
    assert_eq!(mp4v.icon, EntryIcon::Video);
    assert_eq!(mp4v.mime, Some("video/mp4"));
    assert_eq!(mp4v.name, None);
    assert_eq!(mp4v.extension, None);

    let mp4a = resolve_entry(
        Path::new("track.mp4a"),
        EntryKind::File,
        ProbePolicy::NameOnly,
    );
    assert_eq!(mp4a.icon, EntryIcon::Audio);
    assert_eq!(mp4a.mime, Some("audio/mp4"));
    assert_eq!(mp4a.name, None);
    assert_eq!(mp4a.extension, None);
}

#[test]
fn eza_nerd_icons_resolve_directories_filenames_extensions_and_probed_files() {
    let dir_resolved = resolve_entry(
        Path::new("dir"),
        EntryKind::Directory,
        ProbePolicy::NameOnly,
    );

    // Special directories (case-insensitive) and open/closed fallback.
    let special_dirs = [
        (".git", "\u{e5fb}", IconColor::Orange),
        (".github", "\u{e5fd}", IconColor::Purple),
        ("src", "\u{f08de}", IconColor::Cyan),
        ("tests", "\u{f0668}", IconColor::Green),
        ("docs", "\u{f0c82}", IconColor::Blue),
        ("node_modules", "\u{e5fa}", IconColor::Red),
        ("target", "\u{f19fc}", IconColor::Orange),
        (".config", "\u{e5fc}", IconColor::Yellow),
        (".vscode", "\u{f0a1e}", IconColor::Blue),
        (".cargo", "\u{e68b}", IconColor::Orange),
        (".agents", "\u{f06a9}", IconColor::Purple),
    ];
    for (dir, glyph, color) in special_dirs {
        let icon = resolve_nerd_icon(Path::new(dir), EntryKind::Directory, false, &dir_resolved);
        assert_eq!(icon, ResolvedNerdIcon { glyph, color }, "dir {dir}");
    }
    assert_eq!(
        resolve_nerd_icon(
            Path::new("other"),
            EntryKind::Directory,
            false,
            &dir_resolved
        ),
        ResolvedNerdIcon {
            glyph: "\u{e5ff}",
            color: IconColor::Blue,
        }
    );
    assert_eq!(
        resolve_nerd_icon(
            Path::new("other"),
            EntryKind::Directory,
            true,
            &dir_resolved
        ),
        ResolvedNerdIcon {
            glyph: "\u{f115}",
            color: IconColor::Blue,
        }
    );

    // Symlink & special kinds.
    let sym_resolved = resolve_entry(Path::new("lnk"), EntryKind::Symlink, ProbePolicy::NameOnly);
    assert_eq!(
        resolve_nerd_icon(Path::new("lnk"), EntryKind::Symlink, false, &sym_resolved),
        ResolvedNerdIcon {
            glyph: "\u{f0c1}",
            color: IconColor::Cyan,
        }
    );
    let other_resolved = resolve_entry(Path::new("sock"), EntryKind::Other, ProbePolicy::NameOnly);
    assert_eq!(
        resolve_nerd_icon(Path::new("sock"), EntryKind::Other, false, &other_resolved),
        ResolvedNerdIcon {
            glyph: "\u{f1e6}",
            color: IconColor::Yellow,
        }
    );

    // Exact filenames & dotfiles.
    let filenames = [
        ("Cargo.toml", "\u{e68b}", IconColor::Orange),
        ("Dockerfile", "\u{e650}", IconColor::Blue),
        ("docker-compose.yml", "\u{e650}", IconColor::Blue),
        ("Makefile", "\u{e673}", IconColor::Yellow),
        ("README.md", "\u{f00ba}", IconColor::Cyan),
        ("LICENSE", "\u{f02d}", IconColor::Yellow),
        (".gitignore", "\u{f02a2}", IconColor::Orange),
        (".env.local", "\u{f462}", IconColor::Yellow),
        ("AGENTS.md", "\u{f06a9}", IconColor::Purple),
        ("CLAUDE.md", "\u{f06a9}", IconColor::Purple),
        ("dprint.json", "\u{e60b}", IconColor::Cyan),
    ];
    for (name, glyph, color) in filenames {
        let resolved = resolve_entry(Path::new(name), EntryKind::File, ProbePolicy::NameOnly);
        let icon = resolve_nerd_icon(Path::new(name), EntryKind::File, false, &resolved);
        assert_eq!(icon, ResolvedNerdIcon { glyph, color }, "filename {name}");
    }

    // Extensions and compound suffixes (via both resolve_nerd_icon and nerd_for_extension).
    let extensions = [
        ("main.rs", "rs", "\u{e68b}", IconColor::Orange),
        ("script.py", "py", "\u{e606}", IconColor::Yellow),
        ("app.ts", "ts", "\u{e628}", IconColor::Blue),
        ("types.d.ts", "d.ts", "\u{e628}", IconColor::Blue),
        ("server.go", "go", "\u{e65e}", IconColor::Cyan),
        ("settings.toml", "toml", "\u{e6b2}", IconColor::Orange),
        ("schema.sql", "sql", "\u{f1c0}", IconColor::Yellow),
        ("bundle.tar.gz", "tar.gz", "\u{f410}", IconColor::Red),
    ];
    for (filename, ext, glyph, color) in extensions {
        let expected = ResolvedNerdIcon { glyph, color };
        let resolved = resolve_entry(Path::new(filename), EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(
            resolve_nerd_icon(Path::new(filename), EntryKind::File, false, &resolved),
            expected,
            "resolve_nerd_icon({filename})"
        );
        assert_eq!(
            nerd_for_extension(ext),
            Some(expected),
            "nerd_for_extension({ext})"
        );
    }

    // Magic-probed extensionless PNG & ZIP pick up their exact Nerd Font icons via `resolved.extension`.
    let temp = tempfile::tempdir().unwrap();
    let png_path = temp.path().join("magic_png_no_ext");
    fs::write(
        &png_path,
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00",
    )
    .unwrap();
    let probed_png = resolve_entry(&png_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_png.probed);
    assert_eq!(
        resolve_nerd_icon(&png_path, EntryKind::File, false, &probed_png),
        ResolvedNerdIcon {
            glyph: "\u{f1c5}",
            color: IconColor::Magenta,
        }
    );

    let zip_path = temp.path().join("magic_zip_no_ext");
    fs::write(&zip_path, build_stored_zip(b"a.txt", &vec![b'z'; 10_000])).unwrap();
    let probed_zip = resolve_entry(&zip_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
    assert!(probed_zip.probed);
    assert_eq!(
        resolve_nerd_icon(&zip_path, EntryKind::File, false, &probed_zip),
        ResolvedNerdIcon {
            glyph: "\u{f410}",
            color: IconColor::Red,
        }
    );
}

#[test]
fn terminal_palette_icon_styles_are_foreground_only_and_theme_aware() {
    let colored = [
        IconColor::Blue,
        IconColor::Cyan,
        IconColor::Green,
        IconColor::Yellow,
        IconColor::Orange,
        IconColor::Red,
        IconColor::Magenta,
        IconColor::Purple,
        IconColor::Gray,
    ];

    for theme in [Theme::Dark, Theme::Light] {
        // Monochrome always returns empty/default styles with zero SGR escapes.
        let mono = TerminalPalette {
            theme,
            depth: ColorDepth::Monochrome,
        };
        for color in colored.into_iter().chain([IconColor::Default]) {
            let ansi = mono.icon_anstyle(color);
            assert_eq!(ansi, anstyle::Style::new());
            assert_eq!(format!("{ansi}"), "");
            assert_eq!(mono.icon_ratatui(color), Style::new());
        }

        // Colored depths emit foreground-only styles (zero background SGR, no bold/underline).
        for depth in [
            ColorDepth::TrueColor,
            ColorDepth::Ansi256,
            ColorDepth::Ansi16,
        ] {
            let palette = TerminalPalette { theme, depth };
            assert_eq!(
                palette.icon_anstyle(IconColor::Default),
                anstyle::Style::new()
            );
            assert_eq!(palette.icon_ratatui(IconColor::Default), Style::new());

            for color in colored {
                let ansi = palette.icon_anstyle(color);
                assert!(
                    ansi.get_fg_color().is_some(),
                    "{theme:?} {depth:?} {color:?}"
                );
                assert_eq!(ansi.get_bg_color(), None, "{theme:?} {depth:?} {color:?}");
                assert_eq!(
                    ansi.get_effects(),
                    anstyle::Effects::new(),
                    "{theme:?} {depth:?} {color:?}"
                );
                let rendered = format!("{ansi}");
                assert!(!rendered.is_empty());
                assert!(
                    !rendered.contains(";48;") && !rendered.contains("[48;"),
                    "icon style must not emit background SGR: {rendered:?}"
                );

                let tui = palette.icon_ratatui(color);
                assert!(tui.fg.is_some(), "{theme:?} {depth:?} {color:?}");
                assert_eq!(tui.bg, None, "{theme:?} {depth:?} {color:?}");
            }
        }
    }

    // Dark and Light themes pick distinct TrueColor inks for every non-default IconColor.
    let dark = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    let light = TerminalPalette {
        theme: Theme::Light,
        depth: ColorDepth::TrueColor,
    };
    for color in colored {
        assert_ne!(
            dark.icon_anstyle(color),
            light.icon_anstyle(color),
            "{color:?} should differ between Dark and Light themes"
        );
    }
}

struct NerdTreeFixture {
    snapshot: Snapshot,
    reference: SystemTime,
    src_dir: EntryId,
    notes_md: EntryId,
}

fn nerd_tree_fixture() -> NerdTreeFixture {
    let reference = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let root_path = PathBuf::from("project");
    let git_dir_path = root_path.join(".git");
    let src_dir_path = root_path.join("src");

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
            ..make_entry(1, None, root_path.clone(), EntryKind::Directory, 20_000)
        },
        Entry {
            descendants: Counts {
                files: 1,
                directories: 0,
            },
            ..make_entry(
                2,
                Some(1),
                git_dir_path.clone(),
                EntryKind::Directory,
                8_192,
            )
        },
        make_entry(
            3,
            Some(2),
            git_dir_path.join("HEAD"),
            EntryKind::File,
            8_192,
        ),
        Entry {
            descendants: Counts {
                files: 1,
                directories: 0,
            },
            ..make_entry(
                4,
                Some(1),
                src_dir_path.clone(),
                EntryKind::Directory,
                6_144,
            )
        },
        make_entry(
            5,
            Some(4),
            src_dir_path.join("lib.rs"),
            EntryKind::File,
            6_144,
        ),
        make_entry(
            6,
            Some(1),
            root_path.join("Cargo.toml"),
            EntryKind::File,
            3_072,
        ),
        make_entry(
            7,
            Some(1),
            root_path.join("logo.png"),
            EntryKind::File,
            2_048,
        ),
        make_entry(
            8,
            Some(1),
            root_path.join("release.tar.gz"),
            EntryKind::File,
            1_024,
        ),
        make_entry(9, Some(1), root_path.join("notes.md"), EntryKind::File, 512),
        make_entry(
            10,
            Some(1),
            root_path.join("latest-link"),
            EntryKind::Symlink,
            256,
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

    NerdTreeFixture {
        snapshot,
        reference,
        src_dir: EntryId(4),
        notes_md: EntryId(9),
    }
}

fn find_row_y(lines: &[String], needle: &str, label: &str) -> u16 {
    lines
        .iter()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| {
            panic!(
                "{label}: missing row for {needle:?} in:\n{}",
                lines.join("\n")
            )
        }) as u16
}

fn find_symbol_x(buf: &Buffer, area: Rect, y: u16, symbol: &str, label: &str) -> u16 {
    (area.left()..area.right())
        .find(|&x| buf[(x, y)].symbol() == symbol)
        .unwrap_or_else(|| {
            let row: String = (area.left()..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            panic!("{label}: missing symbol {symbol:?} on row {y}: {row:?}")
        })
}

fn assert_nerd_tree_rendering(
    buf: &Buffer,
    area: Rect,
    palette: TerminalPalette,
    base: Style,
    focus: Style,
    label: &str,
) {
    let lines = buffer_lines(buf, area);

    let expected_unselected = [
        ("project", "\u{f115}", IconColor::Blue),
        (".git", "\u{e5fb}", IconColor::Orange),
        ("lib.rs", "\u{e68b}", IconColor::Orange),
        ("Cargo.toml", "\u{e68b}", IconColor::Orange),
        ("logo.png", "\u{f1c5}", IconColor::Magenta),
        ("release.tar.gz", "\u{f410}", IconColor::Red),
        ("latest-link", "\u{f0c1}", IconColor::Cyan),
    ];
    for (name, glyph, color) in expected_unselected {
        let y = find_row_y(&lines, name, label);
        let x = find_symbol_x(buf, area, y, glyph, label);
        let expected_fg = palette.icon_ratatui(color).fg.unwrap();
        assert_eq!(
            buf[(x, y)].fg,
            expected_fg,
            "{label}: unselected {name:?} icon should use {color:?} fg"
        );
        assert_eq!(
            buf[(x, y)].bg,
            base.bg.unwrap(),
            "{label}: unselected {name:?} icon should preserve base bg"
        );
        // Trailing space after the icon must stay in base fg (no color bleed).
        assert_eq!(
            buf[(x + 1, y)].fg,
            base.fg.unwrap(),
            "{label}: {name:?} icon color must not bleed past glyph"
        );
    }

    // Selected row (`src`) renders Nerd Font icon with full-row focus style (no icon fg override).
    let src_y = find_row_y(&lines, "src", label);
    let src_x = find_symbol_x(buf, area, src_y, "\u{f08de}", label);
    assert_eq!(
        buf[(src_x, src_y)].fg,
        focus.fg.unwrap(),
        "{label}: selected row icon must preserve focus fg"
    );
    assert!(
        buf[(src_x, src_y)]
            .modifier
            .contains(Modifier::BOLD | Modifier::UNDERLINED),
        "{label}: selected row icon must preserve focus modifiers"
    );

    // Marked row (`notes.md`) renders Nerd Font icon with REVERSED style (no icon fg override).
    let notes_y = find_row_y(&lines, "notes.md", label);
    let notes_x = find_symbol_x(buf, area, notes_y, "\u{f48a}", label);
    assert_eq!(
        buf[(notes_x, notes_y)].fg,
        base.fg.unwrap(),
        "{label}: marked row icon must preserve base fg"
    );
    assert!(
        buf[(notes_x, notes_y)]
            .modifier
            .contains(Modifier::REVERSED),
        "{label}: marked row icon must preserve REVERSED modifier"
    );
}

fn assert_ascii_style_tree_rendering(
    buf: &Buffer,
    area: Rect,
    palette: TerminalPalette,
    focus: Style,
    label: &str,
) {
    let lines = buffer_lines(buf, area);
    assert!(
        buf.content().iter().all(|cell| cell.symbol().is_ascii()),
        "{label}: IconStyle::Ascii must remain pure ASCII:\n{}",
        lines.join("\n")
    );
    for (name, tag) in [
        ("project", "[D] "),
        (".git", "[D] "),
        ("src", "[D] "),
        ("lib.rs", "[C] "),
        ("Cargo.toml", "[G] "),
        ("logo.png", "[I] "),
        ("release.tar.gz", "[Z] "),
        ("notes.md", "[T] "),
        ("latest-link", "[L] "),
    ] {
        let y = find_row_y(&lines, name, label);
        assert!(
            lines[usize::from(y)].contains(tag),
            "{label}: expected {name:?} row to contain {tag:?}, got {:?}",
            lines[usize::from(y)]
        );
    }

    // Unselected ASCII tag receives IconColor::from(EntryIcon).
    let logo_y = find_row_y(&lines, "logo.png", label);
    let tag_x = lines[usize::from(logo_y)].find("[I] ").unwrap() as u16;
    let expected_fg = palette
        .icon_ratatui(IconColor::from(EntryIcon::Image))
        .fg
        .unwrap();
    for offset in 0..3 {
        assert_eq!(
            buf[(tag_x + offset, logo_y)].fg,
            expected_fg,
            "{label}: [I] cell {offset} should use Image IconColor"
        );
    }

    // Selected row (`src`) keeps focus style on `[D]`.
    let src_y = find_row_y(&lines, "src", label);
    let src_tag_x = lines[usize::from(src_y)].find("[D] ").unwrap() as u16;
    assert_eq!(
        buf[(src_tag_x, src_y)].fg,
        focus.fg.unwrap(),
        "{label}: selected row ASCII tag must preserve focus fg"
    );
}

#[test]
fn tui_tree_and_remote_tree_widgets_render_nerd_and_ascii_icons_with_theme_colors() {
    let fixture = nerd_tree_fixture();
    let area = Rect::new(0, 0, 100, 14);
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    let base = palette.ratatui(StyleRole::Panel);
    let focus = palette.ratatui(StyleRole::Focus);

    // 1. Local TreeWidget (cursor on `src` expanded, `notes.md` marked).
    let mut local_tree = TreeState::new(
        &fixture.snapshot,
        fixture.snapshot.root().id,
        ByteMetric::Allocated,
    );
    local_tree
        .action(&fixture.snapshot, TreeAction::Reveal(fixture.src_dir), 12)
        .unwrap();
    local_tree
        .action(
            &fixture.snapshot,
            TreeAction::SetExpanded(Expansion::Expand),
            12,
        )
        .unwrap();

    let local_marked = |id: EntryId| id == fixture.notes_md;
    let local_widget = |glyphs| TreeWidget {
        state: &local_tree,
        snapshot: &fixture.snapshot,
        glyphs,
        focused: true,
        base,
        focus,
        marked: &local_marked,
        highlighted: &|_| false,
    };

    let mut nerd_buf = Buffer::empty(area);
    local_widget(Glyphs::Utf8).render_with_icons(
        area,
        &mut nerd_buf,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    assert_nerd_tree_rendering(&nerd_buf, area, palette, base, focus, "TreeWidget(Nerd)");

    let mut ascii_style_buf = Buffer::empty(area);
    local_widget(Glyphs::Utf8).render_with_icons(
        area,
        &mut ascii_style_buf,
        fixture.reference,
        IconStyle::Ascii,
        Some(palette),
    );
    assert_ascii_style_tree_rendering(
        &ascii_style_buf,
        area,
        palette,
        focus,
        "TreeWidget(AsciiStyle)",
    );

    // Glyphs::Ascii ignores IconStyle::Nerd and stays pure ASCII (`[D]` for dirs, none for files).
    let mut pure_ascii_buf = Buffer::empty(area);
    local_widget(Glyphs::Ascii).render_with_icons(
        area,
        &mut pure_ascii_buf,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    let pure_ascii_lines = buffer_lines(&pure_ascii_buf, area);
    assert!(
        pure_ascii_buf
            .content()
            .iter()
            .all(|cell| cell.symbol().is_ascii())
    );
    let lib_y = find_row_y(&pure_ascii_lines, "lib.rs", "TreeWidget(Glyphs::Ascii)");
    assert!(!pure_ascii_lines[usize::from(lib_y)].contains("[C]"));

    // 2. RemoteTreeWidget populated from the same snapshot entries.
    let root = fixture.snapshot.root().clone();
    let root_children: Vec<Entry> = fixture
        .snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    let src_dir = fixture.snapshot.entry(fixture.src_dir).unwrap().clone();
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

    let remote_marked = |entry: &Entry| entry.id == fixture.notes_md;
    let remote_widget = |glyphs| RemoteTreeWidget {
        state: &remote_tree,
        glyphs,
        focused: true,
        base,
        focus,
        marked: &remote_marked,
        highlighted: &|_| false,
    };

    let mut remote_nerd_buf = Buffer::empty(area);
    remote_widget(Glyphs::Utf8).render_with_icons(
        area,
        &mut remote_nerd_buf,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    assert_nerd_tree_rendering(
        &remote_nerd_buf,
        area,
        palette,
        base,
        focus,
        "RemoteTreeWidget(Nerd)",
    );

    let mut remote_ascii_buf = Buffer::empty(area);
    remote_widget(Glyphs::Utf8).render_with_icons(
        area,
        &mut remote_ascii_buf,
        fixture.reference,
        IconStyle::Ascii,
        Some(palette),
    );
    assert_ascii_style_tree_rendering(
        &remote_ascii_buf,
        area,
        palette,
        focus,
        "RemoteTreeWidget(AsciiStyle)",
    );
}

#[test]
fn tui_file_types_panel_renders_per_extension_nerd_font_icons() {
    let reference = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let root = PathBuf::from("project");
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
            observed_at: Some(reference),
            modified_at: Some(reference - Duration::from_secs(60)),
            created_at: Some(reference - Duration::from_secs(120)),
            coverage: Coverage::Complete,
            stale: false,
        }
    };

    let entries = vec![
        Entry {
            descendants: Counts {
                files: 6,
                directories: 0,
            },
            ..make_entry(1, None, root.clone(), EntryKind::Directory, 21_000)
        },
        make_entry(2, Some(1), root.join("lib.rs"), EntryKind::File, 6_000),
        make_entry(3, Some(1), root.join("app.py"), EntryKind::File, 5_000),
        make_entry(4, Some(1), root.join("index.ts"), EntryKind::File, 4_000),
        make_entry(5, Some(1), root.join("logo.png"), EntryKind::File, 3_000),
        make_entry(
            6,
            Some(1),
            root.join("bundle.tar.gz"),
            EntryKind::File,
            2_000,
        ),
        make_entry(7, Some(1), root.join("Makefile"), EntryKind::File, 1_000),
    ];
    let snapshot = Snapshot::new(
        EntryId(1),
        entries,
        SnapshotTimes {
            started_at: reference - Duration::from_secs(1),
            finished_at: reference,
            reference_at: reference,
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .unwrap();

    let index = FileTypeIndex::new(&snapshot, EntryId(1), SuffixRules).unwrap();
    let mut panel = TypePanel::new(index, ByteMetric::Apparent);
    let area = Rect::new(0, 0, 60, 10);

    // Nerd Font + UTF-8 renders per-extension Nerd Font v3 icons and falls back for NoExtension.
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    terminal
        .draw(|frame| {
            panel.draw(
                frame,
                area,
                TypePaint {
                    focused: true,
                    glyphs: Glyphs::Utf8,
                    nerd_font: true,
                    panel: Style::default(),
                    focus: Style::default(),
                },
            );
        })
        .unwrap();
    let lines = buffer_lines(terminal.backend().buffer(), area);
    for (ext_label, expected_glyph) in [
        (".rs", "\u{e68b}"),
        (".py", "\u{e606}"),
        (".ts", "\u{e628}"),
        (".png", "\u{f1c5}"),
        (".tar.gz", "\u{f410}"),
        ("No extension", FileIcon::File.glyph(true)),
    ] {
        let y = find_row_y(&lines, ext_label, "TypePanel(nerd_font=true)");
        assert!(
            lines[usize::from(y)].contains(expected_glyph),
            "TypePanel(nerd_font=true): expected {ext_label:?} row to contain {expected_glyph:?}, got {:?}",
            lines[usize::from(y)]
        );
    }

    // nerd_font: false renders ASCII tags cleanly.
    let mut ascii_terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    ascii_terminal
        .draw(|frame| {
            panel.draw(
                frame,
                area,
                TypePaint {
                    focused: true,
                    glyphs: Glyphs::Utf8,
                    nerd_font: false,
                    panel: Style::default(),
                    focus: Style::default(),
                },
            );
        })
        .unwrap();
    let ascii_buf = ascii_terminal.backend().buffer();
    assert!(
        ascii_buf
            .content()
            .iter()
            .all(|cell| cell.symbol().is_ascii()),
        "TypePanel(nerd_font=false) must render pure ASCII tags"
    );

    // Glyphs::Ascii + nerd_font: true must stay pure ASCII (ASCII-purity guard).
    let mut ascii_glyphs_terminal =
        Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    ascii_glyphs_terminal
        .draw(|frame| {
            panel.draw(
                frame,
                area,
                TypePaint {
                    focused: true,
                    glyphs: Glyphs::Ascii,
                    nerd_font: true,
                    panel: Style::default(),
                    focus: Style::default(),
                },
            );
        })
        .unwrap();
    let ascii_glyphs_buf = ascii_glyphs_terminal.backend().buffer();
    assert!(
        ascii_glyphs_buf
            .content()
            .iter()
            .all(|cell| cell.symbol().is_ascii()),
        "TypePanel(glyphs=Ascii, nerd_font=true) must render pure ASCII"
    );
}

#[test]
fn tui_map_app_wires_icon_style_into_tree_panel_and_defaults_to_emoji() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    assert_eq!(Options::default().resolved_icon_style(), IconStyle::Emoji);
    assert_eq!(
        Options {
            icon_style: Some(IconStyle::Nerd),
            ..Options::default()
        }
        .resolved_icon_style(),
        IconStyle::Nerd
    );

    let fixture = nerd_tree_fixture();
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    let area = Rect::new(0, 0, 140, 26);
    let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

    // Default Options (icon_style: None) keeps deterministic Emoji icons in MapApp.
    let mut default_app = MapApp::new(
        &fixture.snapshot,
        Options::default(),
        TerminalMapSource::new(palette),
    );
    default_app.event(press(KeyCode::F(2)), area, 2.0).unwrap();
    let mut default_term = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    default_term
        .draw(|frame| default_app.draw(frame, 2.0).unwrap())
        .unwrap();
    let default_lines = buffer_lines(default_term.backend().buffer(), area);
    let git_default_y = find_row_y(&default_lines, ".git", "MapApp(default)");
    assert!(
        default_lines[usize::from(git_default_y)].contains("📁"),
        "expected Emoji folder icon by default in MapApp, got {:?}",
        default_lines[usize::from(git_default_y)]
    );
    let cargo_default_y = find_row_y(&default_lines, "Cargo.toml", "MapApp(default)");
    assert!(
        default_lines[usize::from(cargo_default_y)].contains("🔧"),
        "expected Emoji config icon by default in MapApp, got {:?}",
        default_lines[usize::from(cargo_default_y)]
    );

    // Explicit IconStyle::Nerd renders eza-style Nerd Font v3 icons with theme colors.
    let mut nerd_app = MapApp::new(
        &fixture.snapshot,
        Options {
            icon_style: Some(IconStyle::Nerd),
            ..Options::default()
        },
        TerminalMapSource::new(palette),
    );
    nerd_app.event(press(KeyCode::F(2)), area, 2.0).unwrap();
    let mut nerd_term = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    nerd_term
        .draw(|frame| nerd_app.draw(frame, 2.0).unwrap())
        .unwrap();
    let nerd_buf = nerd_term.backend().buffer();
    let nerd_lines = buffer_lines(nerd_buf, area);
    let nerd_screen = nerd_lines.join("\n");

    assert!(
        nerd_screen.contains("\u{e5fb} .git"),
        "expected Nerd .git dir icon in MapApp tree pane:\n{nerd_screen}"
    );
    assert!(
        nerd_screen.contains("\u{f08de} src"),
        "expected Nerd src dir icon in MapApp tree pane:\n{nerd_screen}"
    );
    assert!(
        nerd_screen.contains("\u{e68b} Cargo.toml"),
        "expected Nerd Cargo.toml icon in MapApp tree pane:\n{nerd_screen}"
    );
    assert!(
        nerd_screen.contains("\u{f1c5} logo.png"),
        "expected Nerd logo.png icon in MapApp tree pane:\n{nerd_screen}"
    );

    // Verify theme foreground color is applied to unselected Nerd icon in MapApp.
    let logo_y = find_row_y(&nerd_lines, "logo.png", "MapApp(Nerd)");
    let logo_x = find_symbol_x(nerd_buf, area, logo_y, "\u{f1c5}", "MapApp(Nerd)");
    assert_eq!(
        nerd_buf[(logo_x, logo_y)].fg,
        palette.icon_ratatui(IconColor::Magenta).fg.unwrap(),
        "MapApp(Nerd) should pass palette into TreeWidget::render_with_icons"
    );
}

#[test]
fn tui_map_app_uses_renderer_light_palette_for_nerd_icons_even_with_default_options() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Color;

    let fixture = nerd_tree_fixture();
    let light_palette = TerminalPalette {
        theme: Theme::Light,
        depth: ColorDepth::TrueColor,
    };
    let dark_palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    };
    let area = Rect::new(0, 0, 140, 26);
    let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

    // Options::default() leaves options.theme == Dark, matching `--colorscheme light` before sync.
    // FrameSource::palette() must supply light_palette so Light panels get Light icon colors.
    let mut app = MapApp::new(
        &fixture.snapshot,
        Options {
            icon_style: Some(IconStyle::Nerd),
            ..Options::default()
        },
        TerminalMapSource::new(light_palette),
    );
    app.event(press(KeyCode::F(2)), area, 2.0).unwrap();
    let mut term = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    term.draw(|frame| app.draw(frame, 2.0).unwrap()).unwrap();
    let buf = term.backend().buffer();
    let lines = buffer_lines(buf, area);

    for (name, glyph, color) in [
        (".git", "\u{e5fb}", IconColor::Orange),
        ("Cargo.toml", "\u{e68b}", IconColor::Orange),
        ("logo.png", "\u{f1c5}", IconColor::Magenta),
        ("release.tar.gz", "\u{f410}", IconColor::Red),
        ("latest-link", "\u{f0c1}", IconColor::Cyan),
    ] {
        let y = find_row_y(&lines, name, "MapApp(Light+Nerd)");
        let x = find_symbol_x(buf, area, y, glyph, "MapApp(Light+Nerd)");
        let expected_light = light_palette.icon_ratatui(color).fg.unwrap();
        let dark_fg = dark_palette.icon_ratatui(color).fg.unwrap();
        assert_ne!(
            expected_light, dark_fg,
            "Light and Dark TrueColor palettes should differ for {color:?}"
        );
        assert_eq!(
            buf[(x, y)].fg,
            expected_light,
            "MapApp with Light TerminalMapSource must paint Light {color:?} icon for {name:?}"
        );
        assert_eq!(
            buf[(x, y)].bg,
            light_palette.ratatui(StyleRole::Panel).bg.unwrap(),
            "MapApp with Light TerminalMapSource must preserve Light panel bg for {name:?}"
        );
    }

    // Explicit Theme::Monochrome must still suppress icon colors even with a TrueColor source.
    let mut mono_app = MapApp::new(
        &fixture.snapshot,
        Options {
            icon_style: Some(IconStyle::Nerd),
            theme: zdirstat::tui::Theme::Monochrome,
            ..Options::default()
        },
        TerminalMapSource::new(light_palette),
    );
    mono_app.event(press(KeyCode::F(2)), area, 2.0).unwrap();
    let mut mono_term = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    mono_term
        .draw(|frame| mono_app.draw(frame, 2.0).unwrap())
        .unwrap();
    let mono_buf = mono_term.backend().buffer();
    let mono_lines = buffer_lines(mono_buf, area);
    let logo_y = find_row_y(&mono_lines, "logo.png", "MapApp(Monochrome+Nerd)");
    let logo_x = find_symbol_x(
        mono_buf,
        area,
        logo_y,
        "\u{f1c5}",
        "MapApp(Monochrome+Nerd)",
    );
    assert_eq!(
        mono_buf[(logo_x, logo_y)].fg,
        Color::Reset,
        "Theme::Monochrome must keep icon fg reset"
    );
}

#[test]
fn tui_tree_and_remote_tree_unfocused_cursor_row_retains_icon_color() {
    let fixture = nerd_tree_fixture();
    let area = Rect::new(0, 0, 100, 14);
    let palette = TerminalPalette {
        theme: Theme::Light,
        depth: ColorDepth::TrueColor,
    };
    let base = palette.ratatui(StyleRole::Panel);
    let focus = palette.ratatui(StyleRole::Focus);

    // 1. Local TreeWidget with cursor on `src` (expanded, IconColor::Green).
    let mut local_tree = TreeState::new(
        &fixture.snapshot,
        fixture.snapshot.root().id,
        ByteMetric::Allocated,
    );
    local_tree
        .action(&fixture.snapshot, TreeAction::Reveal(fixture.src_dir), 12)
        .unwrap();
    local_tree
        .action(
            &fixture.snapshot,
            TreeAction::SetExpanded(Expansion::Expand),
            12,
        )
        .unwrap();

    let src_resolved = resolve_entry(
        Path::new("project/src"),
        EntryKind::Directory,
        ProbePolicy::NameOnly,
    );
    let expected_src_color = resolve_nerd_icon(
        Path::new("project/src"),
        EntryKind::Directory,
        true,
        &src_resolved,
    )
    .color;
    let expected_src_fg = palette.icon_ratatui(expected_src_color).fg.unwrap();
    assert_ne!(
        expected_src_fg,
        focus.fg.unwrap(),
        "test requires distinct icon fg vs focus fg"
    );

    let mut local_unfocused = Buffer::empty(area);
    TreeWidget {
        state: &local_tree,
        snapshot: &fixture.snapshot,
        glyphs: Glyphs::Utf8,
        focused: false,
        base,
        focus,
        marked: &|_| false,
        highlighted: &|_| false,
    }
    .render_with_icons(
        area,
        &mut local_unfocused,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    let local_unfocused_lines = buffer_lines(&local_unfocused, area);
    let src_y = find_row_y(&local_unfocused_lines, "src", "TreeWidget(unfocused)");
    let src_x = find_symbol_x(
        &local_unfocused,
        area,
        src_y,
        "\u{f08de}",
        "TreeWidget(unfocused)",
    );
    assert_eq!(
        local_unfocused[(src_x, src_y)].fg,
        expected_src_fg,
        "unfocused TreeWidget cursor row should retain icon color"
    );
    assert_eq!(
        local_unfocused[(src_x, src_y)].bg,
        base.bg.unwrap(),
        "unfocused TreeWidget cursor row should preserve base bg"
    );

    let mut local_focused = Buffer::empty(area);
    TreeWidget {
        state: &local_tree,
        snapshot: &fixture.snapshot,
        glyphs: Glyphs::Utf8,
        focused: true,
        base,
        focus,
        marked: &|_| false,
        highlighted: &|_| false,
    }
    .render_with_icons(
        area,
        &mut local_focused,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    let local_focused_lines = buffer_lines(&local_focused, area);
    let src_y = find_row_y(&local_focused_lines, "src", "TreeWidget(focused)");
    let src_x = find_symbol_x(
        &local_focused,
        area,
        src_y,
        "\u{f08de}",
        "TreeWidget(focused)",
    );
    assert_eq!(
        local_focused[(src_x, src_y)].fg,
        focus.fg.unwrap(),
        "focused TreeWidget cursor row should use focus fg"
    );

    // 2. RemoteTreeWidget with cursor on `src` (expanded, IconColor::Green).
    let root = fixture.snapshot.root().clone();
    let root_children: Vec<Entry> = fixture
        .snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    let src_dir = fixture.snapshot.entry(fixture.src_dir).unwrap().clone();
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

    let mut remote_unfocused = Buffer::empty(area);
    RemoteTreeWidget {
        state: &remote_tree,
        glyphs: Glyphs::Utf8,
        focused: false,
        base,
        focus,
        marked: &|_| false,
        highlighted: &|_| false,
    }
    .render_with_icons(
        area,
        &mut remote_unfocused,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    let remote_unfocused_lines = buffer_lines(&remote_unfocused, area);
    let src_y = find_row_y(
        &remote_unfocused_lines,
        "src",
        "RemoteTreeWidget(unfocused)",
    );
    let src_x = find_symbol_x(
        &remote_unfocused,
        area,
        src_y,
        "\u{f08de}",
        "RemoteTreeWidget(unfocused)",
    );
    assert_eq!(
        remote_unfocused[(src_x, src_y)].fg,
        expected_src_fg,
        "unfocused RemoteTreeWidget cursor row should retain icon color"
    );
    assert_eq!(
        remote_unfocused[(src_x, src_y)].bg,
        base.bg.unwrap(),
        "unfocused RemoteTreeWidget cursor row should preserve base bg"
    );

    let mut remote_focused = Buffer::empty(area);
    RemoteTreeWidget {
        state: &remote_tree,
        glyphs: Glyphs::Utf8,
        focused: true,
        base,
        focus,
        marked: &|_| false,
        highlighted: &|_| false,
    }
    .render_with_icons(
        area,
        &mut remote_focused,
        fixture.reference,
        IconStyle::Nerd,
        Some(palette),
    );
    let remote_focused_lines = buffer_lines(&remote_focused, area);
    let src_y = find_row_y(&remote_focused_lines, "src", "RemoteTreeWidget(focused)");
    let src_x = find_symbol_x(
        &remote_focused,
        area,
        src_y,
        "\u{f08de}",
        "RemoteTreeWidget(focused)",
    );
    assert_eq!(
        remote_focused[(src_x, src_y)].fg,
        focus.fg.unwrap(),
        "focused RemoteTreeWidget cursor row should use focus fg"
    );
}
