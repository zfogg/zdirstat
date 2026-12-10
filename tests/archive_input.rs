use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, UNIX_EPOCH},
};

use flate2::{
    Compression,
    write::{DeflateEncoder, GzEncoder},
};
use rawzip::{CompressionMethod, ZipArchiveWriter, path::EntryPath, time::UtcDateTime};
use zdirstat::{
    archive::{ArchiveError, ArchiveLimits, open_archive, open_archive_with_limits},
    map::{
        CellRect, Glyphs, LayoutRequest, MapLayout, TerminalFrame, TerminalMetrics, TerminalText,
        TerminalViewport, Treemap,
    },
    palette::{ColorDepth, TerminalPalette, Theme},
    png_export::{PngOptions, encode_png},
    snapshot::{ByteMetric, Bytes, Counts, Coverage, Entry, EntryKind, Snapshot},
    tui::{MapApp, Options, TerminalMapSource},
};

const MTIME: u64 = 1_742_000_000;
const ZIP_FIXTURE: &[u8] = include_bytes!("fixtures/archives/nested.zip");
const TAR_FIXTURE: &[u8] = include_bytes!("fixtures/archives/nested.tar");
const GZIP_TAR_FIXTURE: &[u8] = include_bytes!("fixtures/archives/nested.tar.gz");

fn zip(rows: &[(&[u8], &[u8], u32)], encrypted: bool) -> Vec<u8> {
    let mut zip = ZipArchiveWriter::new(Vec::new());
    for &(name, data, mode) in rows {
        let (mut entry, config) = zip
            .new_file(EntryPath::verbatim(name))
            .compression_method(CompressionMethod::DEFLATE)
            .last_modified(UtcDateTime::from_unix(MTIME as i64))
            .unix_permissions(mode)
            .encrypted(encrypted)
            .start()
            .unwrap();
        let mut body = config.wrap(DeflateEncoder::new(&mut entry, Compression::default()));
        body.write_all(data).unwrap();
        let (compressor, descriptor) = body.finish().unwrap();
        compressor.finish().unwrap();
        entry.finish(descriptor).unwrap();
    }
    zip.finish().unwrap()
}

fn append_tar(tar: &mut tar::Builder<Vec<u8>>, name: &[u8], data: &[u8], kind: tar::EntryType) {
    let mut header = tar::Header::new_gnu();
    header.as_old_mut().name[..name.len()].copy_from_slice(name);
    header.set_mode(0o644);
    header.set_size(data.len() as u64);
    header.set_mtime(MTIME);
    header.set_entry_type(kind);
    if kind.is_symlink() || kind.is_hard_link() {
        header.as_old_mut().linkname[..7].copy_from_slice(b"outside");
    }
    header.set_cksum();
    tar.append(&header, data).unwrap();
}

fn tar_files(rows: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for &(name, data) in rows {
        append_tar(&mut tar, name, data, tar::EntryType::Regular);
    }
    tar.into_inner().unwrap()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut writer = GzEncoder::new(Vec::new(), Compression::default());
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

fn input(temp: &tempfile::TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let path = temp.path().join(name);
    fs::write(&path, bytes).unwrap();
    path
}

fn entry<'a>(snapshot: &'a Snapshot, name: &str) -> &'a Entry {
    snapshot
        .entries()
        .find(|row| row.path == Path::new(name))
        .unwrap()
}

#[test]
fn reads_zip_tar_and_gzip_tar_without_creating_paths_or_reading_nested_archives() {
    let temp = tempfile::tempdir().unwrap();
    let paths: [(&str, &[u8]); 3] = [
        ("ZIP from signature", ZIP_FIXTURE),
        ("uncompressed tar.data", TAR_FIXTURE),
        ("backup.tar.gz", GZIP_TAR_FIXTURE),
    ];
    for (name, bytes) in &paths {
        let path = input(&temp, name, bytes);
        let expected_path = path.clone();
        let snapshot = open_archive(&path).unwrap().unwrap();
        let archive = snapshot.archive().unwrap();
        let root = snapshot.root();
        assert_eq!(archive.container(), expected_path);
        assert_eq!(archive.container_bytes(), bytes.len() as u64);
        assert_eq!(snapshot.display_path(root), expected_path);
        assert!(root.path.as_os_str().is_empty());
        assert_eq!(root.coverage, Coverage::Complete);
        assert_eq!(
            root.descendants,
            Counts {
                files: 2,
                directories: 2
            }
        );
        assert_eq!(root.subtree_bytes.apparent, Bytes::Known(1030));
        assert_eq!(root.subtree_bytes.allocated, Bytes::Unknown);
        assert!(entry(&snapshot, "dir/deep").modified_at.is_none());
        let member = entry(&snapshot, "dir/deep/payload");
        assert_eq!(
            member.modified_at,
            Some(UNIX_EPOCH + Duration::from_secs(MTIME))
        );
        assert_eq!(member.observed_bytes.apparent, Bytes::Known(1024));
        assert_eq!(member.observed_bytes.allocated, Bytes::Unknown);
        assert_eq!(entry(&snapshot, "dir/nested.zip").kind, EntryKind::File);
        if name.starts_with("ZIP") {
            assert!(
                archive
                    .compressed_bytes(member.id)
                    .is_some_and(|n| n < 1024)
            );
        } else {
            assert_eq!(archive.compressed_bytes(member.id), None);
        }
        assert_eq!(fs::read(path).unwrap(), *bytes);
    }
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), paths.len());
}

#[test]
fn virtual_paths_and_partial_coverage_survive_unsafe_or_conflicting_members() {
    let temp = tempfile::tempdir().unwrap();
    let rows: &[(&[u8], &[u8], u32)] = &[
        (b"dir/payload", b"original", 0o100644),
        (b"./dir/payload", b"duplicate", 0o100644),
        (b"leaf", b"x", 0o100644),
        (b"leaf/child", b"conflict", 0o100644),
        (b"/absolute", b"x", 0o100644),
        (b"../escape", b"x", 0o100644),
        (b"inner/../../escape", b"x", 0o100644),
        (b"C:/absolute", b"x", 0o100644),
        (b"inner\\escape", b"x", 0o100644),
        (b"dir/raw-\xff", b"raw", 0o100644),
        (b"dir/raw-%FF", b"literal", 0o100644),
        (b"dir/control-\x1b", b"text", 0o100644),
        (b"symbolic", b"outside", 0o120777),
    ];
    let path = input(&temp, "paths.zip", &zip(rows, false));
    let snapshot = open_archive(&path).unwrap().unwrap();
    assert_eq!(snapshot.issues().len(), 7);
    assert_eq!(snapshot.root().coverage, Coverage::Partial);
    assert_eq!(entry(&snapshot, "dir").coverage, Coverage::Partial);
    assert_eq!(
        entry(&snapshot, "dir/payload").observed_bytes.apparent,
        Bytes::Known(8)
    );
    assert_eq!(
        entry(&snapshot, "dir/raw-%FF").observed_bytes.apparent,
        Bytes::Known(3)
    );
    assert_eq!(
        entry(&snapshot, "dir/raw-%25FF").observed_bytes.apparent,
        Bytes::Known(7)
    );
    assert_eq!(
        entry(&snapshot, "dir/control-%1B").observed_bytes.apparent,
        Bytes::Known(4)
    );
    assert_eq!(entry(&snapshot, "symbolic").kind, EntryKind::Symlink);
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(23));
    assert!(snapshot.entries().all(|row| row.object.is_none()));
    assert!(
        snapshot
            .entries()
            .all(|row| row.path.as_os_str().is_empty() || row.path.is_relative())
    );
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn tar_supports_gnu_long_names_pax_timestamps_and_unresolved_links() {
    let temp = tempfile::tempdir().unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let long = format!("nested/{}", "x".repeat(150));
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(4);
    header.set_mtime(MTIME);
    tar.append_data(&mut header, &long, &b"long"[..]).unwrap();
    tar.append_pax_extensions([
        ("path", &b"nested/pax\nname"[..]),
        ("mtime", &b"-0.125"[..]),
    ])
    .unwrap();
    append_tar(&mut tar, b"short", b"pax", tar::EntryType::Regular);
    append_tar(&mut tar, b"nested", b"", tar::EntryType::Directory);
    append_tar(&mut tar, b"symlink", b"", tar::EntryType::Symlink);
    append_tar(&mut tar, b"hardlink", b"", tar::EntryType::Link);
    let path = input(&temp, "metadata.tar", &tar.into_inner().unwrap());
    let snapshot = open_archive(&path).unwrap().unwrap();
    assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(7));
    assert_eq!(
        entry(&snapshot, &long).observed_bytes.apparent,
        Bytes::Known(4)
    );
    assert_eq!(
        entry(&snapshot, "nested").modified_at,
        Some(UNIX_EPOCH + Duration::from_secs(MTIME))
    );
    assert_eq!(
        entry(&snapshot, "nested/pax%0Aname").modified_at,
        Some(UNIX_EPOCH - Duration::from_millis(125))
    );
    assert_eq!(entry(&snapshot, "symlink").kind, EntryKind::Symlink);
    assert_eq!(entry(&snapshot, "hardlink").kind, EntryKind::Other);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn empty_archives_and_stable_ids() {
    let temp = tempfile::tempdir().unwrap();
    let tar = tar_files(&[]);
    for (name, bytes) in [
        ("empty.zip", zip(&[], false)),
        ("empty.tar", tar.clone()),
        ("empty.tar.gz", gzip(&tar)),
    ] {
        let snapshot = open_archive(&input(&temp, name, &bytes)).unwrap().unwrap();
        assert_eq!(snapshot.entries().len(), 1);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(0));
        assert_eq!(snapshot.root().subtree_bytes.allocated, Bytes::Unknown);
    }
    let input_path = input(
        &temp,
        "ids.tar",
        &tar_files(&[(b"z", b"1"), (b"a/x", b"2")]),
    );
    let sorted_ids = |snapshot: Snapshot| {
        snapshot
            .entries()
            .map(|row| (row.path.clone(), row.id))
            .collect::<BTreeMap<_, _>>()
    };
    let first = sorted_ids(open_archive(&input_path).unwrap().unwrap());
    fs::write(&input_path, tar_files(&[(b"a/x", b"2"), (b"z", b"1")])).unwrap();
    assert_eq!(
        first,
        sorted_ids(open_archive(&input_path).unwrap().unwrap())
    );
}

#[test]
fn classifies_error_categories_before_returning_any_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    assert!(
        open_archive(&input(&temp, "ordinary.txt", b"plain text"))
            .unwrap()
            .is_none()
    );
    let mut padded = vec![0; 512];
    padded.extend(b"ordinary file data");
    assert!(
        open_archive(&input(&temp, "padded.bin", &padded))
            .unwrap()
            .is_none()
    );
    assert!(open_archive(temp.path()).unwrap().is_none());
    assert!(matches!(
        open_archive(&temp.path().join("missing.zip")),
        Err(ArchiveError::Io(_))
    ));
    let standalone = gzip(b"not a TAR archive");
    let unsupported: [(&str, &[u8], &str); 4] = [
        (
            "opaque-gzip",
            &standalone,
            "gzip stream does not contain a TAR archive",
        ),
        (
            "bzip2",
            include_bytes!("fixtures/archives/nested.tar.bz2"),
            "bzip2 wrapper",
        ),
        (
            "xz",
            include_bytes!("fixtures/archives/nested.tar.xz"),
            "xz wrapper",
        ),
        (
            "zstandard",
            include_bytes!("fixtures/archives/nested.tar.zst"),
            "Zstandard wrapper",
        ),
    ];
    for (name, contents, expected) in unsupported {
        assert!(
            matches!(
                open_archive(&input(&temp, name, contents)),
                Err(ArchiveError::Unsupported(feature)) if feature == expected
            ),
            "{name}"
        );
    }
    let encrypted = zip(&[(b"member", b"contents", 0o100644)], true);
    assert!(matches!(
        open_archive(&input(&temp, "encrypted.zip", &encrypted)),
        Err(ArchiveError::Encrypted)
    ));
    let mut bad_crc = gzip(&tar_files(&[(b"file", b"contents")]));
    let index = bad_crc.len() - 8;
    bad_crc[index] ^= 0xff;
    let mut truncated_zip = zip(&[(b"member", b"contents", 0o100644)], false);
    truncated_zip.truncate(truncated_zip.len() - 4);
    let tar = tar_files(&[(b"file", &[0; 2048])]);
    let mut bad_tar = tar.clone();
    bad_tar[0] = b'y';
    for (name, contents) in [
        ("pretends.zip", b"just text".to_vec()),
        ("truncated.zip", truncated_zip),
        ("truncated.tar", tar[..1024].to_vec()),
        ("checksum.tar", bad_tar),
        ("checksum.tar.gz", bad_crc),
        ("broken.tar.gz", b"wrong signature".to_vec()),
    ] {
        assert!(
            matches!(
                open_archive(&input(&temp, name, &contents)),
                Err(ArchiveError::Corrupt(_))
            ),
            "{name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn inaccessible_archive_reports_the_original_io_error() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let path = input(&temp, "unreadable.tar", &tar_files(&[]));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o0)).unwrap();
    let result = open_archive(&path);
    let denied = fs::File::open(&path).is_err();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    if denied {
        assert!(
            matches!(result, Err(ArchiveError::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied)
        );
    }
}

#[test]
fn applies_input_metadata_virtual_tree_and_stream_limits() {
    let temp = tempfile::tempdir().unwrap();
    let zipped = input(
        &temp,
        "limit.zip",
        &zip(&[(b"deep/path/member", b"bytes", 0o100644)], false),
    );
    let tar = tar_files(&[(b"deep/path/member", &[0; 4096])]);
    let gzipped = input(&temp, "limit.tar.gz", &gzip(&tar));
    for (path, expected, limits) in [
        (
            &zipped,
            "archive record count",
            ArchiveLimits {
                max_entries: 0,
                ..ArchiveLimits::default()
            },
        ),
        (
            &zipped,
            "virtual entry count",
            ArchiveLimits {
                max_entries: 2,
                ..ArchiveLimits::default()
            },
        ),
        (
            &zipped,
            "member path depth",
            ArchiveLimits {
                max_depth: 2,
                ..ArchiveLimits::default()
            },
        ),
        (
            &zipped,
            "member path length",
            ArchiveLimits {
                max_path_bytes: 3,
                ..ArchiveLimits::default()
            },
        ),
        (
            &zipped,
            "member length",
            ArchiveLimits {
                max_member_bytes: 3,
                ..ArchiveLimits::default()
            },
        ),
        (
            &zipped,
            "ZIP central directory size",
            ArchiveLimits {
                max_metadata_bytes: 12,
                ..ArchiveLimits::default()
            },
        ),
        (
            &gzipped,
            "encoded gzip stream length",
            ArchiveLimits {
                max_stream_bytes: 1,
                ..ArchiveLimits::default()
            },
        ),
        (
            &gzipped,
            "decoded gzip stream length",
            ArchiveLimits {
                max_stream_bytes: 1024,
                ..ArchiveLimits::default()
            },
        ),
    ] {
        assert!(
            matches!(open_archive_with_limits(path, limits), Err(ArchiveError::Limit(name)) if name == expected),
            "{expected}"
        );
    }
    let mut extensions = tar::Builder::new(Vec::new());
    extensions
        .append_pax_extensions([("ignored", &[b'x'; 100][..])])
        .unwrap();
    append_tar(&mut extensions, b"file", b"x", tar::EntryType::Regular);
    let path = input(&temp, "extensions.tar", &extensions.into_inner().unwrap());
    assert!(matches!(
        open_archive_with_limits(
            &path,
            ArchiveLimits {
                max_metadata_bytes: 16,
                ..ArchiveLimits::default()
            }
        ),
        Err(ArchiveError::Limit("TAR extension metadata"))
    ));
}

#[test]
fn archive_metric_and_fallback_match_across_stdout_tui_and_png() {
    use ratatui::{Terminal, backend::TestBackend};

    let temp = tempfile::tempdir().unwrap();
    let path = input(
        &temp,
        "shared.zip",
        &zip(&[(b"folder/payload", &[0; 8192], 0o100644)], false),
    );
    let snapshot = open_archive(&path).unwrap().unwrap();
    let root = snapshot.root().id;
    let clip = CellRect {
        left: 0,
        top: 0,
        right: 120,
        bottom: 40,
    };
    let metrics = TerminalMetrics::default();
    let layout = metrics
        .treemap()
        .layout(
            &snapshot,
            LayoutRequest {
                root,
                metric: ByteMetric::Allocated,
                bounds: metrics.bounds(120, 40),
            },
        )
        .unwrap();
    assert_eq!(layout.metric, ByteMetric::Apparent);
    let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
    let output = TerminalText {
        glyphs: Glyphs::Ascii,
    }
    .render(&snapshot, &layout, &frame, clip, ByteMetric::Allocated);
    for expected in [
        "shared.zip",
        "Apparent: 8.0 KiB",
        "Allocated: unknown",
        "Archive uncompressed bytes (allocated unavailable)",
        "Container file length:",
    ] {
        assert!(output.contains(expected), "{expected}");
    }

    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::new(
        &snapshot,
        Options::default(),
        TerminalMapSource::new(palette),
    );
    for (width, height, caption) in [
        (120, 40, "Archive uncompressed bytes (fallback)"),
        (80, 24, "Archive uncompressed (fallback)"),
    ] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, 2.0).unwrap())
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.contains("shared.zip"));
        assert!(rows.contains(caption), "{caption}: {rows}");
        assert!(rows.contains("8.0 KiB"));
    }

    let options = PngOptions::new(480, 240)
        .unwrap()
        .with_requested_metric(ByteMetric::Allocated);
    let layout = Treemap::default()
        .layout(
            &snapshot,
            LayoutRequest {
                root,
                metric: ByteMetric::Allocated,
                bounds: options.map_bounds(),
            },
        )
        .unwrap();
    let mut png = Vec::new();
    encode_png(&mut png, &snapshot, &layout, options, |role| {
        Theme::Dark.png_style(role)
    })
    .unwrap();
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut pixels).unwrap();
    let metadata: BTreeMap<_, _> = reader
        .info()
        .utf8_text
        .iter()
        .map(|chunk| (chunk.keyword.as_str(), chunk.get_text().unwrap()))
        .collect();
    assert!(metadata["Root"].ends_with("shared.zip"));
    assert_eq!(
        metadata["Total"],
        "Archive uncompressed bytes (fallback) / 8192 B"
    );
    assert_eq!(
        metadata["Container file length"],
        format!("{} B", fs::metadata(path).unwrap().len())
    );
}

#[test]
fn positional_cli_reads_supported_archives_and_preserves_inputs_on_export_errors() {
    let temp = tempfile::tempdir().unwrap();
    let run = || Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    for (name, contents) in [
        ("backup.zip", ZIP_FIXTURE),
        ("backup.tar", TAR_FIXTURE),
        ("backup.tar.gz", GZIP_TAR_FIXTURE),
    ] {
        let path = input(&temp, name, contents);
        let result = run().arg(&path).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains("Apparent: 1.0 KiB"), "{text}");
        assert!(
            text.contains("Archive uncompressed bytes (allocated unavailable)"),
            "{text}"
        );
        let output = temp.path().join(format!("{name}.png"));
        let result = run()
            .arg(&path)
            .args(["--width", "480", "--height", "240", "--output-file"])
            .arg(&output)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let data = fs::read(output).unwrap();
        let reader = png::Decoder::new(Cursor::new(data)).read_info().unwrap();
        let total = reader
            .info()
            .utf8_text
            .iter()
            .find(|chunk| chunk.keyword == "Total")
            .unwrap();
        assert_eq!(
            total.get_text().unwrap(),
            "Archive uncompressed bytes (fallback) / 1030 B"
        );
        assert_eq!(fs::read(path).unwrap(), contents);
    }

    let bad = input(&temp, "broken.zip", b"truncated");
    let previous = input(&temp, "existing.txt", b"previous export");
    let result = run()
        .arg(bad)
        .arg("--output-file")
        .arg(&previous)
        .output()
        .unwrap();
    assert!(
        !result.status.success() && result.stdout.is_empty(),
        "{result:?}"
    );
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("corrupt archive")
    );
    assert_eq!(fs::read(previous).unwrap(), b"previous export");

    let alias = input(&temp, "archive.txt", ZIP_FIXTURE);
    let result = run()
        .arg(&alias)
        .arg("--output-file")
        .arg(&alias)
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("refers to the input archive")
    );
    assert_eq!(fs::read(alias).unwrap(), ZIP_FIXTURE);
    assert!(!temp.path().join("dir").exists());
}
