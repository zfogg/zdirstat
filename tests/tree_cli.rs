#[allow(dead_code)]
#[path = "support/test_port.rs"]
mod test_port;

use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{self, BufRead, BufReader, ErrorKind, Seek, SeekFrom, Write},
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use flate2::{Compression, write::DeflateEncoder};
use rawzip::{CompressionMethod, ZipArchiveWriter, path::EntryPath, time::UtcDateTime};
use zdirstat::{
    api::{Api, ListenerConfig, Refresh, RefreshReply},
    index::Index,
    map::Glyphs,
    snapshot::Bytes,
    util::format::{ByteUnits, display_path, format_byte_measure},
};

const WAIT: Duration = Duration::from_secs(10);
const BASE_MTIME_SECS: u64 = 1_700_000_000;
const DAY_SECS: u64 = 86_400;
const SPARSE_APPARENT_BYTES: u64 = 4 * 1024 * 1024;
const HARDLINK_BYTES: u64 = 16_384;
const VALID_PNG_HEADER: &[u8] =
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00";

const ALL_SORTS: [&str; 7] = [
    "size",
    "size-asc",
    "name",
    "modified",
    "modified-asc",
    "created",
    "created-asc",
];

fn day_time(day_offset: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(BASE_MTIME_SECS + day_offset * DAY_SECS)
}

fn binary(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    command
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", cwd.join("xdg"))
        .env("XDG_STATE_HOME", cwd.join("state-home"))
        .env("HOME", cwd.join("home"))
        .env("USERPROFILE", cwd.join("home"))
        .env("PROGRAMDATA", cwd.join("programdata"))
        .env("APPDATA", cwd.join("appdata"))
        .env("LOCALAPPDATA", cwd.join("localappdata"))
        .env("ZDIRSTAT_ENDPOINT", test_port::endpoint())
        .env_remove("ZDIRSTAT_API_TOKEN_FILE")
        .env_remove("ZDIRSTAT_API_CA_FILE")
        .env_remove("ZDIRSTAT_OUTPUT")
        .env_remove("ZDIRSTAT_COLOR")
        .env_remove("ZDIRSTAT_COLORSCHEME")
        .env_remove("ZDIRSTAT_GLYPHS")
        .env_remove("ZDIRSTAT_METRIC")
        .env_remove("ZDIRSTAT_AGE")
        .env_remove("ZDIRSTAT_SCAN_METHOD")
        .env_remove("ZDIRSTAT_ICONS")
        .env_remove("ZDIRSTAT_MOUSE")
        .env_remove("ZDIRSTAT_READ_ONLY")
        .env_remove("ZDIRSTAT_FPS")
        .env_remove("ZDIRSTAT_DEPTH")
        .env_remove("ZDIRSTAT_DISPLAY_DEPTH")
        .env_remove("ZDIRSTAT_SUMMARIZE")
        .env_remove("ZDIRSTAT_SORT")
        .env_remove("ZDIRSTAT_BARS")
        .env_remove("EZA_ICONS_AUTO")
        .env_remove("NERD_FONT")
        .env_remove("TERM_PROGRAM")
        .env_remove("NO_COLOR")
        .env_remove("WT_SESSION")
        .env_remove("TERM")
        .env_remove("COLORTERM")
        .env_remove("LC_ALL")
        .env_remove("LC_CTYPE")
        .env_remove("LANG");
    command
}

#[cfg(target_os = "linux")]
fn dead_loopback_endpoint() -> String {
    use std::net::{Ipv4Addr, TcpListener};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}

fn run_tree(cwd: &Path, args: &[&str]) -> Output {
    binary(cwd).arg("tree").args(args).output().unwrap()
}

fn run_tree_with_path(cwd: &Path, args: &[&str], target: &Path) -> Output {
    binary(cwd)
        .arg("tree")
        .args(args)
        .arg(target)
        .output()
        .unwrap()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed (code={:?})\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout_str(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout must be valid UTF-8")
}

fn assert_plain(text: &str, ascii: bool) {
    assert!(!text.contains('\x1b'), "unexpected ESC in:\n{text}");
    assert!(!ascii || text.is_ascii(), "expected pure ASCII in:\n{text}");
    for line in text.lines() {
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

fn line_index(output: &str, needle: &str) -> usize {
    output
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("expected a line containing {needle:?} in:\n{output}"))
}

fn write_sized_file(path: &Path, size: usize, fill: u8, modified: SystemTime) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(&vec![fill; size])?;
    file.set_times(FileTimes::new().set_modified(modified))?;
    file.sync_all()
}

fn write_png_file(path: &Path, size: usize, modified: SystemTime) -> io::Result<()> {
    let mut buf = VALID_PNG_HEADER.to_vec();
    buf.resize(size, 0x5a);
    let mut file = File::create_new(path)?;
    file.write_all(&buf)?;
    file.set_times(FileTimes::new().set_modified(modified))?;
    file.sync_all()
}

fn create_sparse_file(path: &Path, modified: SystemTime) -> io::Result<(bool, Option<u64>)> {
    drop(File::create_new(path)?);

    #[cfg(windows)]
    {
        let _ = Command::new("fsutil.exe")
            .args(["sparse", "setflag"])
            .arg(path)
            .output();
    }

    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(SPARSE_APPARENT_BYTES - 1))?;
    file.write_all(&[1])?;
    file.set_times(FileTimes::new().set_modified(modified))?;
    file.sync_all()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        let allocated = metadata.blocks() * 512;
        Ok((allocated < metadata.len(), Some(allocated)))
    }
    #[cfg(windows)]
    {
        use filesize::PathExt;
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
        let metadata = file.metadata()?;
        drop(file);
        let is_sparse = metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0;
        let allocated = path.size_on_disk().ok();
        Ok((
            is_sparse && allocated.is_none_or(|bytes| bytes < SPARSE_APPARENT_BYTES),
            allocated,
        ))
    }
}

struct TreeFixture {
    temp: tempfile::TempDir,
    root: PathBuf,
    hard_link: bool,
    sparse: bool,
    sparse_allocated: Option<u64>,
}

impl TreeFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let raw_root = temp.path().join("workspace");
        fs::create_dir_all(raw_root.join("src/core/deep")).unwrap();
        fs::create_dir_all(raw_root.join("docs")).unwrap();
        fs::create_dir_all(raw_root.join("assets")).unwrap();
        fs::create_dir_all(raw_root.join("archives")).unwrap();
        fs::create_dir_all(raw_root.join("empty_dir")).unwrap();
        fs::create_dir_all(raw_root.join("many")).unwrap();

        // 4 MiB apparent sparse file (oldest mtime: day 10).
        let (sparse, sparse_allocated) =
            create_sparse_file(&raw_root.join("sparse.bin"), day_time(10)).unwrap();

        // Non-resident (>= 4 KiB) files with strictly distinct sizes and mtimes.
        write_sized_file(
            &raw_root.join("archives/pack.tar.gz"),
            131_072,
            b'z',
            day_time(40),
        )
        .unwrap();
        write_png_file(&raw_root.join("assets/logo.png"), 40_960, day_time(50)).unwrap();

        let original = raw_root.join("src/original.rs");
        write_sized_file(&original, HARDLINK_BYTES as usize, b'h', day_time(60)).unwrap();
        let hard_link = match fs::hard_link(&original, raw_root.join("docs/hardlink.rs")) {
            Ok(()) => true,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::Unsupported | ErrorKind::PermissionDenied
                ) || cfg!(windows) && matches!(error.raw_os_error(), Some(1 | 50)) =>
            {
                false
            }
            Err(error) => panic!("hard link creation failed: {error}"),
        };

        write_sized_file(&raw_root.join("docs/guide.md"), 10_240, b'd', day_time(65)).unwrap();
        write_sized_file(
            &raw_root.join("src/core/deep/leaf.rs"),
            12_288,
            b'l',
            day_time(70),
        )
        .unwrap();

        // Extensionless file containing valid PNG magic bytes for probe_local verification.
        write_png_file(&raw_root.join("magic_img"), 6_144, day_time(80)).unwrap();
        write_sized_file(&raw_root.join("config.json"), 5_120, b'c', day_time(90)).unwrap();

        // 12 numbered files inside `many/` (sizes ascending 500..=1600, mtimes descending)
        // so size, size-asc, name, modified, and modified-asc all produce distinct orders.
        for idx in 1..=12u64 {
            let size = (400 + idx * 100) as usize;
            let modified = day_time(35 - idx);
            write_sized_file(
                &raw_root.join(format!("many/item_{idx:02}.txt")),
                size,
                b'm',
                modified,
            )
            .unwrap();
        }

        let root = dunce::canonicalize(&raw_root).unwrap();
        Self {
            temp,
            root,
            hard_link,
            sparse,
            sparse_allocated,
        }
    }

    fn env_cwd(&self) -> &Path {
        self.temp.path()
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn expected_apparent_bytes(&self) -> u64 {
        // Exact single-charged sum:
        // sparse.bin (4,194,304) + pack.tar.gz (131,072) + logo.png (40,960)
        // + original.rs/hardlink.rs counted ONCE (16,384) + guide.md (10,240)
        // + leaf.rs (12,288) + magic_img (6,144) + config.json (5,120)
        // + many/item_01..12 (500 + 600 + ... + 1600 = 12,600)
        SPARSE_APPARENT_BYTES
            + 131_072
            + 40_960
            + HARDLINK_BYTES
            + 10_240
            + 12_288
            + 6_144
            + 5_120
            + 12_600
    }
}

fn populate_index(root: &Path, database: &Path) -> Index {
    let index = Index::open(database).unwrap();
    let update = index
        .scan_with_method(root, false, |_| ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    index
}

struct FakeRefresh(PathBuf);

impl Refresh for FakeRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        vec![self.0.clone()]
    }

    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Fresh
    }
}

struct SpawnedServer(Child);

impl SpawnedServer {
    fn start(command: &mut Command) -> (Self, String) {
        let mut server = Self(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let output = server.0.stdout.take().unwrap();
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Some(endpoint) = line.strip_prefix("zdirstat API listening at ")
                    && send.send(endpoint.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        let endpoint = recv.recv_timeout(WAIT).expect("API startup endpoint");
        (server, endpoint)
    }
}

impl Drop for SpawnedServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn create_zip_archive(rows: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut zip = ZipArchiveWriter::new(Vec::new());
    for &(name, data) in rows {
        let (mut entry, config) = zip
            .new_file(EntryPath::verbatim(name))
            .compression_method(CompressionMethod::DEFLATE)
            .last_modified(UtcDateTime::from_unix(BASE_MTIME_SECS as i64))
            .unix_permissions(0o644)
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

/// Normalize a tree's body rows into `(size_without_partial, pct, bar, connectors_and_name)`
/// so walk (`Coverage::Complete`) and unfenced NTFS MFT (`Coverage::Partial`) outputs can
/// be compared structurally with exact size, percentage, bar, depth, and connector parity.
#[cfg(any(windows, target_os = "linux"))]
fn normalized_tree_structure(text: &str) -> (String, Vec<(String, String, String, String)>) {
    fn split_at_chars(text: &str, count: usize) -> (&str, &str) {
        match text.char_indices().nth(count) {
            Some((idx, _)) => text.split_at(idx),
            None => (text, ""),
        }
    }

    fn is_bar_char(ch: char) -> bool {
        matches!(
            ch,
            '█' | '▏' | '▎' | '▍' | '▌' | '▋' | '▊' | '▉' | '░' | '#' | '-'
        )
    }

    let mut lines = text.lines();
    let header = lines
        .next()
        .unwrap_or("")
        .replace(" · partial coverage", "")
        .replace(" | partial coverage", "");
    let body: Vec<&str> = lines.collect();
    let Some(&root_line) = body.first() else {
        return (header, Vec::new());
    };

    // Derive fixed leading prefix column widths from the root entry row:
    // `<size>  <pct(4)>  [<bar>  ]<tail>`
    let first_non_space = root_line
        .find(|ch: char| ch != ' ')
        .expect("root row must contain size column");
    let size_end = root_line[first_non_space..]
        .find("  ")
        .map(|offset| first_non_space + offset)
        .expect("root row must separate size column with two spaces");
    let size_width = root_line[..size_end].chars().count();

    let (_, after_size) = split_at_chars(root_line, size_width);
    let after_sep1 = after_size
        .strip_prefix("  ")
        .expect("expected two-space separator after size");
    let (_pct, after_pct) = split_at_chars(after_sep1, 4);
    let after_sep2 = after_pct
        .strip_prefix("  ")
        .expect("expected two-space separator after percentage");

    let bar_chars = after_sep2.chars().take_while(|&ch| is_bar_char(ch)).count();
    let bar_width = if bar_chars > 0 && split_at_chars(after_sep2, bar_chars).1.starts_with("  ") {
        Some(bar_chars)
    } else {
        None
    };
    let prefix_chars = size_width + 2 + 4 + 2 + bar_width.map_or(0, |width| width + 2);

    let rows = body
        .into_iter()
        .map(|line| {
            let (prefix, tail_if_more) = split_at_chars(line, prefix_chars);
            if prefix.chars().count() == prefix_chars && prefix.chars().all(|ch| ch == ' ') {
                // Omitted-count row (`… N more` or `... N more`) has blank prefix columns;
                // preserve any ancestor guide spaces after the fixed prefix.
                return (
                    String::new(),
                    String::new(),
                    String::new(),
                    tail_if_more.to_owned(),
                );
            }

            let (size_col, rest) = split_at_chars(line, size_width);
            let rest = rest
                .strip_prefix("  ")
                .unwrap_or_else(|| panic!("missing separator after size in row: {line:?}"));
            let (pct_col, rest) = split_at_chars(rest, 4);
            let rest = rest
                .strip_prefix("  ")
                .unwrap_or_else(|| panic!("missing separator after pct in row: {line:?}"));
            let (bar_col, tail) = if let Some(width) = bar_width {
                let (bar, after_bar) = split_at_chars(rest, width);
                let tail = after_bar
                    .strip_prefix("  ")
                    .unwrap_or_else(|| panic!("missing separator after bar in row: {line:?}"));
                (bar.to_owned(), tail.to_owned())
            } else {
                (String::new(), rest.to_owned())
            };

            let size = size_col.trim().trim_end_matches(" partial").to_owned();
            (size, pct_col.to_owned(), bar_col, tail)
        })
        .collect();
    (header, rows)
}

// ============================================================================
// 1. Walk path: metrics, glyphs, depths, limits, sorts, hard links, sparse
// ============================================================================

#[test]
fn walk_covers_metrics_glyphs_depths_limits_sorts_hardlinks_and_sparse() {
    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();

    // --- Full UTF-8 apparent walk (depth 4, limit 50) ---
    let utf8_apparent = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&utf8_apparent);
    let text = stdout_str(&utf8_apparent);
    assert_plain(&text, false);

    let expected_root_size = format_byte_measure(
        Bytes::Known(fixture.expected_apparent_bytes()),
        ByteUnits::Iec,
    );
    let header = text.lines().next().unwrap();
    assert_eq!(
        header,
        format!(
            "{} · apparent · sort: size-asc · depth 4",
            display_path(root, Glyphs::Utf8)
        )
    );

    // Root row exact single-charged total + 100% + direct child count.
    let root_row = text.lines().nth(1).unwrap();
    assert!(
        root_row.contains(&expected_root_size)
            && root_row.contains("100%")
            && root_row.contains("workspace/ (9)"),
        "unexpected root row: {root_row}\nfull output:\n{text}"
    );

    // 4-level depth reached + UTF-8 connectors + icons including magic-probed PNG.
    assert!(text.contains("├── ") && text.contains("└── ") && text.contains("│   "));
    assert!(find_line(&text, "pack.tar.gz").contains("📦 pack.tar.gz"));
    assert!(find_line(&text, "logo.png").contains("📷 logo.png"));
    assert!(
        find_line(&text, "magic_img").contains("📷 magic_img"),
        "local walk must probe extensionless PNG magic bytes:\n{text}"
    );
    assert!(find_line(&text, "leaf.rs").contains("📜 leaf.rs"));
    assert!(find_line(&text, "guide.md").contains("📝 guide.md"));
    assert!(find_line(&text, "config.json").contains("🔧 config.json"));
    assert!(find_line(&text, "empty_dir/").contains("📁 empty_dir/ (0)"));
    assert!(find_line(&text, "many/").contains("📂 many/ (12)"));
    assert!(
        !text.contains(" more"),
        "default summarize=false must not truncate:\n{text}"
    );

    // Hard link single-charge accounting:
    // Lexically "docs/hardlink.rs" < "src/original.rs", so docs/hardlink.rs is charged
    // 16.0 KiB and src/original.rs is the uncharged alias (0 B + "(hardlink)").
    if fixture.hard_link {
        let docs_line = find_line(&text, "docs/");
        assert!(docs_line.contains("26.0 KiB"), "docs/ row: {docs_line}");
        let hardlink_line = find_line(&text, "hardlink.rs");
        assert!(
            hardlink_line.contains("16.0 KiB") && !hardlink_line.contains("(hardlink)"),
            "charged hardlink row: {hardlink_line}"
        );
        let src_line = find_line(&text, "src/");
        assert!(src_line.contains("12.0 KiB"), "src/ row: {src_line}");
        let original_line = find_line(&text, "original.rs");
        assert!(
            original_line.contains("0 B") && original_line.contains("(hardlink)"),
            "uncharged hardlink alias row: {original_line}"
        );
    }

    // --- Pure ASCII walk ---
    let ascii_apparent = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&ascii_apparent);
    let ascii_text = stdout_str(&ascii_apparent);
    assert_plain(&ascii_text, true);
    assert!(ascii_text.contains(" | apparent | sort: size-asc | depth 4"));
    assert!(ascii_text.contains("|-- ") && ascii_text.contains("`-- "));
    assert!(ascii_text.contains("leaf.rs"));
    if fixture.hard_link {
        assert!(find_line(&ascii_text, "original.rs").contains("(hardlink)"));
    }

    // --- Allocated vs Apparent metric (sparse file verification) ---
    let walk_alloc = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "allocated",
            "--glyphs",
            "utf8",
            "--display-depth",
            "1",
        ],
        root,
    );
    assert_success(&walk_alloc);
    let alloc_text = stdout_str(&walk_alloc);
    assert_plain(&alloc_text, false);
    assert!(
        alloc_text
            .lines()
            .next()
            .unwrap()
            .contains(" · allocated · sort: size-asc · depth 1")
    );
    if fixture.sparse {
        let sparse_apparent_row = find_line(&text, "sparse.bin");
        let sparse_alloc_row = find_line(&alloc_text, "sparse.bin");
        assert!(sparse_apparent_row.contains("4.0 MiB"));
        assert!(
            !sparse_alloc_row.contains("4.0 MiB"),
            "sparse file should allocate less than 4.0 MiB:\n{alloc_text}"
        );
        // Under default size-asc sort (biggest at bottom):
        // Under apparent bytes, sparse.bin (4 MiB) sits BELOW archives/ (128 KiB).
        assert!(line_index(&text, "archives/") < line_index(&text, "sparse.bin"));
        // Under allocated bytes, when sparse allocation is smaller than 128 KiB,
        // archives/ moves BELOW sparse.bin.
        if fixture
            .sparse_allocated
            .is_some_and(|bytes| bytes < 131_072)
        {
            assert!(
                line_index(&alloc_text, "sparse.bin") < line_index(&alloc_text, "archives/"),
                "expected archives/ below sparse.bin under allocated size-asc:\n{alloc_text}"
            );
        }
    }

    // --- Display depth sweep: --display-depth 0..=4 and infinity ---
    for depth in 0..=4usize {
        let depth_str = depth.to_string();
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--display-depth",
                &depth_str,
            ],
            root,
        );
        assert_success(&out);
        let body = stdout_str(&out);
        assert!(
            body.lines()
                .next()
                .unwrap()
                .ends_with(&format!("depth {depth}"))
        );
        match depth {
            0 => {
                assert_eq!(
                    body.lines().count(),
                    2,
                    "depth 0 must show only header+root"
                );
                assert!(!body.contains("sparse.bin"));
            }
            1 => {
                assert!(body.contains("src/"));
                assert!(!body.contains("core/"));
                assert!(!body.contains("pack.tar.gz"));
                // Default --depth infinity still accounts for nested files inside src/!
                assert!(
                    !find_line(&body, "src/").contains("unavailable"),
                    "unlimited recursion depth must account for src/ contents:\n{body}"
                );
                assert!(!body.lines().next().unwrap().contains("partial coverage"));
            }
            2 => {
                assert!(body.contains("core/"));
                assert!(body.contains("pack.tar.gz"));
                assert!(!body.contains("deep/"));
                assert!(!body.contains("leaf.rs"));
            }
            3 => {
                assert!(body.contains("deep/"));
                assert!(!body.contains("leaf.rs"));
            }
            4 => {
                assert!(body.contains("leaf.rs"));
            }
            _ => unreachable!(),
        }
    }

    // --display-depth infinity renders all levels and shows `depth infinity` in the header.
    let inf_display = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "infinity",
        ],
        root,
    );
    assert_success(&inf_display);
    let inf_body = stdout_str(&inf_display);
    assert!(
        inf_body.lines().next().unwrap().ends_with("depth infinity"),
        "expected depth infinity header:\n{inf_body}"
    );
    assert!(inf_body.contains("leaf.rs"));

    // Finite --depth 1 genuinely stops local filesystem recursion at depth 1.
    let recur_depth_1 = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--depth",
            "1",
        ],
        root,
    );
    assert!(
        recur_depth_1.status.success(),
        "finite --depth 1 failed: {recur_depth_1:?}"
    );
    let recur_stderr = String::from_utf8_lossy(&recur_depth_1.stderr);
    assert!(
        recur_stderr.contains("partial coverage"),
        "expected partial coverage warning on stderr: {recur_stderr:?}",
    );
    let recur_body = stdout_str(&recur_depth_1);
    assert!(recur_body.lines().next().unwrap().contains("depth 1"));
    assert!(
        recur_body
            .lines()
            .next()
            .unwrap()
            .contains("partial coverage"),
        "finite --depth 1 over subdirectories must report partial coverage:\n{recur_body}"
    );
    assert!(
        find_line(&recur_body, "src/").contains("unavailable"),
        "untraversed depth-1 directory must show unavailable size:\n{recur_body}"
    );
    assert!(
        !find_line(&recur_body, "src/").contains("(0)"),
        "untraversed depth-1 directory must not falsely show (0) children:\n{recur_body}"
    );

    // --- Summarize toggle on a directory exceeding the default 20-entry non-TTY budget ---
    let many = root.join("many");
    let bulk_dir = fixture.temp.path().join("bulk_summarize");
    fs::create_dir_all(&bulk_dir).unwrap();
    for idx in 1..=25u64 {
        write_sized_file(
            &bulk_dir.join(format!("bulk_{idx:02}.txt")),
            (100 * idx) as usize,
            b'b',
            day_time(20),
        )
        .unwrap();
    }
    for (glyphs, marker_prefix) in [("utf8", "… "), ("ascii", "... ")] {
        let sum_out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                glyphs,
                "--display-depth",
                "1",
                "--summarize=true",
            ],
            &bulk_dir,
        );
        assert_success(&sum_out);
        let body = stdout_str(&sum_out);
        assert_plain(&body, glyphs == "ascii");
        let file_rows = body
            .lines()
            .filter(|line| line.contains("bulk_") && line.contains(".txt"))
            .count();
        assert_eq!(file_rows, 20, "summarize=true glyphs={glyphs}\n{body}");
        let expected = format!("{marker_prefix}5 more");
        assert!(
            body.contains(&expected),
            "expected {expected:?} in:\n{body}"
        );
        assert!(body.contains("bulk_25.txt"));
        assert!(!body.contains("bulk_01.txt"));

        let full_out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                glyphs,
                "--display-depth",
                "1",
                "--summarize=false",
            ],
            &bulk_dir,
        );
        assert_success(&full_out);
        let full_body = stdout_str(&full_out);
        assert_eq!(
            full_body
                .lines()
                .filter(|line| line.contains("bulk_") && line.contains(".txt"))
                .count(),
            25
        );
        assert!(!full_body.contains("more"));
    }

    // --- All 7 `--sort` variants on `many/` ---
    for sort in ALL_SORTS {
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--display-depth",
                "1",
                "--sort",
                sort,
            ],
            &many,
        );
        assert_success(&out);
        let body = stdout_str(&out);
        assert!(
            body.lines()
                .next()
                .unwrap()
                .contains(&format!("sort: {sort}")),
            "missing sort label for {sort}:\n{body}"
        );
        let items: Vec<&str> = body
            .lines()
            .filter_map(|line| {
                let idx = line.find("item_")?;
                Some(&line[idx..])
            })
            .collect();
        assert_eq!(items.len(), 12, "sort={sort}\n{body}");
        match sort {
            "size" => {
                assert_eq!(items[0], "item_12.txt");
                assert_eq!(items[11], "item_01.txt");
            }
            "size-asc" => {
                assert_eq!(items[0], "item_01.txt");
                assert_eq!(items[11], "item_12.txt");
            }
            "name" => {
                assert_eq!(items[0], "item_01.txt");
                assert_eq!(items[11], "item_12.txt");
            }
            "modified" => {
                // item_01.txt has newest mtime (day 34), item_12.txt has oldest (day 23).
                assert_eq!(items[0], "item_01.txt");
                assert_eq!(items[11], "item_12.txt");
            }
            "modified-asc" => {
                assert_eq!(items[0], "item_12.txt");
                assert_eq!(items[11], "item_01.txt");
            }
            "created" | "created-asc" => {
                // Creation time may be unavailable or close on some Linux filesystems,
                // so verify all 12 items are returned deterministically without error.
                assert!(items.contains(&"item_01.txt") && items.contains(&"item_12.txt"));
            }
            _ => unreachable!(),
        }
    }
}

// ============================================================================
// 2. Local SQLite index path: parity with walk, cached reads, --refresh-index
// ============================================================================

#[test]
fn local_sqlite_index_matches_walk_reads_cache_and_refreshes_mutations() {
    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();
    let db = fixture.temp.path().join("index.sqlite3");
    let db_str = db.to_str().unwrap();

    // Populate SQLite index before any disk mutations.
    let _index = populate_index(root, &db);

    // Capture baseline walk outputs across metrics, glyphs, depths, limits, and sorts.
    let cases: Vec<(&Path, Vec<&str>)> = vec![
        (
            root,
            vec![
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--icons",
                "never",
                "--display-depth",
                "4",
            ],
        ),
        (
            root,
            vec![
                "--metric",
                "apparent",
                "--glyphs",
                "ascii",
                "--display-depth",
                "4",
            ],
        ),
        (
            root,
            vec![
                "--metric",
                "allocated",
                "--glyphs",
                "utf8",
                "--icons",
                "never",
                "--display-depth",
                "3",
            ],
        ),
        (
            root,
            vec![
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--icons",
                "never",
                "--display-depth",
                "1",
                "--summarize=true",
            ],
        ),
    ];

    let mut baselines = Vec::new();
    for (target, flags) in &cases {
        let mut walk_args = vec!["--indexed=false", "--scan-method", "walk"];
        walk_args.extend(flags.iter().copied());
        let out = run_tree_with_path(cwd, &walk_args, target);
        assert_success(&out);
        baselines.push(stdout_str(&out));
    }

    // Also capture all 7 sort baselines on `many/`.
    let many = root.join("many");
    let mut sort_baselines = Vec::new();
    for sort in ALL_SORTS {
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--icons",
                "never",
                "--display-depth",
                "1",
                "--summarize=true",
                "--sort",
                sort,
            ],
            &many,
        );
        assert_success(&out);
        sort_baselines.push((sort, stdout_str(&out)));
    }

    // Verify magic-byte probing boundary: local walk probes `magic_img` -> 📷,
    // while cached SQLite index uses NameOnly -> 📄.
    let walk_icons = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "always",
            "--display-depth",
            "1",
        ],
        root,
    );
    assert_success(&walk_icons);
    assert!(find_line(&stdout_str(&walk_icons), "magic_img").contains("📷 magic_img"));

    // Mutate the directory on disk AFTER committing the SQLite index!
    fs::write(root.join("config.json"), vec![b'C'; 92_160]).unwrap();
    fs::write(root.join("added_after_index.bin"), vec![b'A'; 65_536]).unwrap();

    // Cached SQLite reads must ignore the disk mutation and match pre-mutation walk byte-for-byte.
    for ((target, flags), expected) in cases.iter().zip(baselines.iter()) {
        let mut idx_args = vec!["--indexed", "--index-file", db_str];
        idx_args.extend(flags.iter().copied());
        let out = run_tree_with_path(cwd, &idx_args, target);
        assert_success(&out);
        let actual = stdout_str(&out);
        assert_eq!(
            actual, *expected,
            "SQLite cached tree differed from walk for flags={flags:?}"
        );
        assert!(!actual.contains("added_after_index.bin"));
    }

    for (sort, expected) in &sort_baselines {
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed",
                "--index-file",
                db_str,
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--icons",
                "never",
                "--display-depth",
                "1",
                "--summarize=true",
                "--sort",
                sort,
            ],
            &many,
        );
        assert_success(&out);
        assert_eq!(
            stdout_str(&out),
            *expected,
            "SQLite cached sort={sort} differed from walk"
        );
    }

    // Cached index with UTF-8 icons uses NameOnly on `magic_img`.
    let idx_icons = run_tree_with_path(
        cwd,
        &[
            "--indexed",
            "--index-file",
            db_str,
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "always",
            "--display-depth",
            "1",
        ],
        root,
    );
    assert_success(&idx_icons);
    assert!(find_line(&stdout_str(&idx_icons), "magic_img").contains("📄 magic_img"));

    // `--refresh-index` scans and commits the disk mutations.
    let refreshed = run_tree_with_path(
        cwd,
        &[
            "--indexed",
            "--index-file",
            db_str,
            "--refresh-index",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "2",
        ],
        root,
    );
    assert!(
        refreshed.status.success(),
        "refresh failed: {}",
        String::from_utf8_lossy(&refreshed.stderr)
    );
    let refreshed_text = stdout_str(&refreshed);
    assert!(find_line(&refreshed_text, "added_after_index.bin").contains("64.0 KiB"));
    assert!(find_line(&refreshed_text, "config.json").contains("90.0 KiB"));

    // Subsequent cached read without `--refresh-index` now sees the committed refresh.
    let post_refresh = run_tree_with_path(
        cwd,
        &[
            "--indexed",
            "--index-file",
            db_str,
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "never",
            "--display-depth",
            "2",
        ],
        root,
    );
    assert_success(&post_refresh);
    let post_text = stdout_str(&post_refresh);
    assert!(find_line(&post_text, "added_after_index.bin").contains("64.0 KiB"));
    assert!(find_line(&post_text, "config.json").contains("90.0 KiB"));
}

// ============================================================================
// 3. Remote HTTP API server path: in-process Api + real `zdirstat server`
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_api_in_process_and_spawned_server_match_walk_and_local_index() {
    let fixture = TreeFixture::new();
    let root = fixture.root().to_path_buf();
    let cwd = fixture.env_cwd().to_path_buf();
    let db = fixture.temp.path().join("index.sqlite3");

    let index = populate_index(&root, &db);

    // Baseline outputs from walk and local SQLite index.
    let walk_utf8 = {
        let cwd = cwd.clone();
        let root = root.clone();
        tokio::task::spawn_blocking(move || {
            let out = run_tree_with_path(
                &cwd,
                &[
                    "--indexed=false",
                    "--scan-method",
                    "walk",
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "utf8",
                    "--icons",
                    "never",
                    "--display-depth",
                    "4",
                ],
                &root,
            );
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap()
    };

    let walk_ascii_alloc = {
        let cwd = cwd.clone();
        let root = root.clone();
        tokio::task::spawn_blocking(move || {
            let out = run_tree_with_path(
                &cwd,
                &[
                    "--indexed=false",
                    "--scan-method",
                    "walk",
                    "--metric",
                    "allocated",
                    "--glyphs",
                    "ascii",
                    "--display-depth",
                    "3",
                ],
                &root,
            );
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap()
    };

    let local_idx_utf8 = {
        let cwd = cwd.clone();
        let root = root.clone();
        let db = db.clone();
        tokio::task::spawn_blocking(move || {
            let out = run_tree_with_path(
                &cwd,
                &[
                    "--indexed",
                    "--index-file",
                    db.to_str().unwrap(),
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "utf8",
                    "--icons",
                    "never",
                    "--display-depth",
                    "4",
                ],
                &root,
            );
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap()
    };
    assert_eq!(walk_utf8, local_idx_utf8);

    // --- (a) In-process Api::new(index, Arc::new(FakeRefresh)) on port 0 ---
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let inproc_endpoint = format!("http://{}", bound.addresses()[0]);
    let server_task = tokio::spawn(bound.serve(std::future::pending()));

    // Verify `--endpoint <url>` and `--server <url>` match walk & local SQLite index identically.
    for flag in ["--endpoint", "--server"] {
        let cwd = cwd.clone();
        let root = root.clone();
        let endpoint = inproc_endpoint.clone();
        let actual = tokio::task::spawn_blocking(move || {
            let out = run_tree_with_path(
                &cwd,
                &[
                    "--indexed",
                    flag,
                    &endpoint,
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "utf8",
                    "--icons",
                    "never",
                    "--display-depth",
                    "4",
                ],
                &root,
            );
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap();
        assert_eq!(
            actual, walk_utf8,
            "in-process API ({flag}) differed from walk/local index"
        );
    }

    // Verify allocated ASCII + all 7 sort orders on `many/` via in-process API.
    {
        let cwd = cwd.clone();
        let root = root.clone();
        let endpoint = inproc_endpoint.clone();
        let actual = tokio::task::spawn_blocking(move || {
            let out = run_tree_with_path(
                &cwd,
                &[
                    "--indexed",
                    "--endpoint",
                    &endpoint,
                    "--metric",
                    "allocated",
                    "--glyphs",
                    "ascii",
                    "--display-depth",
                    "3",
                ],
                &root,
            );
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap();
        assert_eq!(actual, walk_ascii_alloc);
    }

    let many = root.join("many");
    for sort in ALL_SORTS {
        let cwd = cwd.clone();
        let many = many.clone();
        let endpoint = inproc_endpoint.clone();
        let (walk_sorted, remote_sorted) = tokio::task::spawn_blocking(move || {
            let walk = run_tree_with_path(
                &cwd,
                &[
                    "--indexed=false",
                    "--scan-method",
                    "walk",
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "ascii",
                    "--display-depth",
                    "1",
                    "--sort",
                    sort,
                ],
                &many,
            );
            assert_success(&walk);
            let remote = run_tree_with_path(
                &cwd,
                &[
                    "--indexed",
                    "--endpoint",
                    &endpoint,
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "ascii",
                    "--display-depth",
                    "1",
                    "--sort",
                    sort,
                ],
                &many,
            );
            assert_success(&remote);
            (stdout_str(&walk), stdout_str(&remote))
        })
        .await
        .unwrap();
        assert_eq!(
            remote_sorted, walk_sorted,
            "remote API sort={sort} differed from walk"
        );
    }

    server_task.abort();
    drop(index);

    // --- (b) Smoke test against real spawned `zdirstat server --port 0 --index-file <db>` ---
    let (_spawned_server, spawned_endpoint) = {
        let mut cmd = binary(&cwd);
        cmd.args(["server", "--port", "0", "--index-file"]).arg(&db);
        SpawnedServer::start(&mut cmd)
    };

    for flag in ["--endpoint", "--server"] {
        let cwd = cwd.clone();
        let root = root.clone();
        let endpoint = spawned_endpoint.clone();
        let actual = tokio::task::spawn_blocking(move || {
            let out = run_tree_with_path(
                &cwd,
                &[
                    "--indexed",
                    flag,
                    &endpoint,
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "utf8",
                    "--icons",
                    "never",
                    "--display-depth",
                    "4",
                ],
                &root,
            );
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap();
        assert_eq!(
            actual, walk_utf8,
            "spawned `zdirstat server` ({flag}) differed from walk/local index"
        );
    }

    // Also verify ZDIRSTAT_ENDPOINT env var routes `--indexed` to the spawned server.
    {
        let cwd = cwd.clone();
        let root = root.clone();
        let endpoint = spawned_endpoint.clone();
        let actual = tokio::task::spawn_blocking(move || {
            let out = binary(&cwd)
                .env("ZDIRSTAT_ENDPOINT", &endpoint)
                .args([
                    "tree",
                    "--indexed",
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "utf8",
                    "--icons",
                    "never",
                    "--display-depth",
                    "4",
                ])
                .arg(&root)
                .output()
                .unwrap();
            assert_success(&out);
            stdout_str(&out)
        })
        .await
        .unwrap();
        assert_eq!(actual, walk_utf8);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_mode_falls_back_to_local_scan_when_live_server_excludes_or_lacks_path() {
    struct BusyRefresh {
        root: PathBuf,
        hits: Arc<AtomicUsize>,
    }

    impl Refresh for BusyRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            vec![self.root.clone()]
        }

        fn request(&self, _: &Path) -> RefreshReply {
            self.hits.fetch_add(1, Ordering::SeqCst);
            RefreshReply::Busy
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();

    let indexed_root = temp.path().join("indexed_root");
    let unindexed_outside = temp.path().join("unindexed_outside");
    fs::create_dir_all(&indexed_root).unwrap();
    fs::create_dir_all(&unindexed_outside).unwrap();
    write_sized_file(&indexed_root.join("tracked.txt"), 4_096, b't', day_time(20)).unwrap();
    write_png_file(&indexed_root.join("tracked_magic"), 4_096, day_time(22)).unwrap();
    write_png_file(
        &unindexed_outside.join("outside_magic"),
        8_192,
        day_time(25),
    )
    .unwrap();

    let indexed_root = dunce::canonicalize(&indexed_root).unwrap();
    let unindexed_outside = dunce::canonicalize(&unindexed_outside).unwrap();

    let db = temp.path().join("index.sqlite3");
    let index = populate_index(&indexed_root, &db);

    let server_hits = Arc::new(AtomicUsize::new(0));
    let api = Api::new(
        index.clone(),
        Arc::new(BusyRefresh {
            root: indexed_root.clone(),
            hits: Arc::clone(&server_hits),
        }),
    )
    .unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let endpoint = format!("http://{}", bound.addresses()[0]);
    let server_task = tokio::spawn(bound.serve(std::future::pending()));

    // 0. Positive control: auto-mode on fresh `indexed_root` contacts `ZDIRSTAT_ENDPOINT` and
    //    serves the remote cached index (`probe_local = false`, so extensionless PNG
    //    `tracked_magic` keeps the generic file icon `📄` instead of local magic-probed `📷`).
    {
        let before = server_hits.load(Ordering::SeqCst);
        let cwd = cwd.clone();
        let root = indexed_root.clone();
        let endpoint = endpoint.clone();
        tokio::task::spawn_blocking(move || {
            let out = binary(&cwd)
                .env("ZDIRSTAT_ENDPOINT", &endpoint)
                .args([
                    "tree",
                    "--scan-method",
                    "walk",
                    "--metric",
                    "apparent",
                    "--glyphs",
                    "utf8",
                ])
                .arg(&root)
                .output()
                .unwrap();
            assert_success(&out);
            let text = stdout_str(&out);
            assert!(
                find_line(&text, "tracked.txt").contains("4.0 KiB"),
                "expected cached indexed entry tracked.txt:\n{text}"
            );
            assert!(
                find_line(&text, "tracked_magic").contains("📄 tracked_magic"),
                "positive control must serve remote cached index without local magic probing:\n{text}"
            );
        })
        .await
        .unwrap();
        assert!(
            server_hits.load(Ordering::SeqCst) > before,
            "auto-mode on indexed_root must contact ZDIRSTAT_ENDPOINT"
        );
    }

    // Create an unindexed subdirectory under the configured root AFTER committing the index so
    // `service_is_live` returns `true` (`ServerLive`), exercising `open_server_tree`'s fallback.
    let unindexed_child = indexed_root.join("newly_created");
    fs::create_dir(&unindexed_child).unwrap();
    write_png_file(&unindexed_child.join("fresh_magic"), 6_144, day_time(30)).unwrap();

    // 1. Default auto-mode (`zdirstat tree <unindexed_outside>`) with neither `--indexed` nor
    //    `--indexed=false` against a live server whose configured scope excludes the directory:
    //    contacts the live server first, then falls back cleanly to local scan with exit 0.
    //    Also verify explicit `--indexed` on `unindexed_outside` fails instead of falling back.
    {
        let before = server_hits.load(Ordering::SeqCst);
        {
            let cwd = cwd.clone();
            let outside = unindexed_outside.clone();
            let endpoint = endpoint.clone();
            tokio::task::spawn_blocking(move || {
                let out = binary(&cwd)
                    .env("ZDIRSTAT_ENDPOINT", &endpoint)
                    .args([
                        "tree",
                        "--scan-method",
                        "walk",
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                    ])
                    .arg(&outside)
                    .output()
                    .unwrap();
                assert_success(&out);
                let text = stdout_str(&out);
                assert!(
                    find_line(&text, "outside_magic").contains("📷 outside_magic"),
                    "expected local scan fallback with magic-byte icon:\n{text}"
                );
                assert!(find_line(&text, "outside_magic").contains("8.0 KiB"));
            })
            .await
            .unwrap();
        }
        let after_auto = server_hits.load(Ordering::SeqCst);
        assert!(
            after_auto > before,
            "auto-mode on unindexed_outside must contact ZDIRSTAT_ENDPOINT before falling back"
        );

        // Explicit `--indexed --endpoint <endpoint>` on `unindexed_outside` refuses to fall back.
        {
            let cwd = cwd.clone();
            let outside = unindexed_outside.clone();
            let endpoint = endpoint.clone();
            tokio::task::spawn_blocking(move || {
                let out = binary(&cwd)
                    .args([
                        "tree",
                        "--indexed",
                        "--endpoint",
                        &endpoint,
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                    ])
                    .arg(&outside)
                    .output()
                    .unwrap();
                assert!(
                    !out.status.success(),
                    "explicit --indexed --endpoint on excluded path must fail instead of falling back\nstdout:\n{}",
                    String::from_utf8_lossy(&out.stdout)
                );
                assert!(
                    !out.stderr.is_empty(),
                    "explicit --indexed --endpoint failure must explain the error on stderr"
                );
            })
            .await
            .unwrap();
        }
        assert!(
            server_hits.load(Ordering::SeqCst) > after_auto,
            "explicit --indexed --endpoint on unindexed_outside must contact the server"
        );
    }

    // 2. Default auto-mode against an unindexed child INSIDE the server's configured scope
    //    (`ZDIRSTAT_ENDPOINT` -> `service_is_live` == true -> `ServerLive` -> local fallback).
    {
        let before = server_hits.load(Ordering::SeqCst);
        {
            let cwd = cwd.clone();
            let child = unindexed_child.clone();
            let endpoint = endpoint.clone();
            tokio::task::spawn_blocking(move || {
                let out = binary(&cwd)
                    .env("ZDIRSTAT_ENDPOINT", &endpoint)
                    .args([
                        "tree",
                        "--scan-method",
                        "walk",
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                    ])
                    .arg(&child)
                    .output()
                    .unwrap();
                assert_success(&out);
                let text = stdout_str(&out);
                assert!(
                    find_line(&text, "fresh_magic").contains("📷 fresh_magic"),
                    "expected ServerLive fallback to local scan with magic-byte icon:\n{text}"
                );
                assert!(find_line(&text, "fresh_magic").contains("6.0 KiB"));
            })
            .await
            .unwrap();
        }
        let after_walk = server_hits.load(Ordering::SeqCst);
        assert!(
            after_walk > before,
            "auto-mode on unindexed_child must contact ZDIRSTAT_ENDPOINT before falling back"
        );

        // Explicit `--indexed` against `ZDIRSTAT_ENDPOINT` for an unindexed child inside the
        // server's configured scope fails instead of silently falling back to a local scan.
        {
            let cwd = cwd.clone();
            let child = unindexed_child.clone();
            let endpoint = endpoint.clone();
            tokio::task::spawn_blocking(move || {
                let out = binary(&cwd)
                    .env("ZDIRSTAT_ENDPOINT", &endpoint)
                    .args([
                        "tree",
                        "--indexed",
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                    ])
                    .arg(&child)
                    .output()
                    .unwrap();
                assert!(
                    !out.status.success(),
                    "explicit --indexed on unindexed child under live server must fail\nstdout:\n{}",
                    String::from_utf8_lossy(&out.stdout)
                );
                assert!(
                    !out.stderr.is_empty(),
                    "explicit --indexed failure on unindexed child must report error on stderr"
                );
            })
            .await
            .unwrap();
        }
        let after_explicit = server_hits.load(Ordering::SeqCst);
        assert!(
            after_explicit > after_walk,
            "explicit --indexed on unindexed_child must contact ZDIRSTAT_ENDPOINT"
        );

        // Also verify bare `zdirstat tree <unindexed_child>` with zero extra flags exits 0
        // after contacting `ZDIRSTAT_ENDPOINT`.
        {
            let cwd = cwd.clone();
            let child = unindexed_child.clone();
            let endpoint = endpoint.clone();
            tokio::task::spawn_blocking(move || {
                let bare = binary(&cwd)
                    .env("ZDIRSTAT_ENDPOINT", &endpoint)
                    .arg("tree")
                    .arg(&child)
                    .output()
                    .unwrap();
                assert!(
                    bare.status.success(),
                    "bare auto-mode tree failed:\nstderr:\n{}",
                    String::from_utf8_lossy(&bare.stderr)
                );
                assert!(stdout_str(&bare).contains("fresh_magic"));
            })
            .await
            .unwrap();
        }
        assert!(
            server_hits.load(Ordering::SeqCst) > after_explicit,
            "bare auto-mode on unindexed_child must contact ZDIRSTAT_ENDPOINT before falling back"
        );
    }

    server_task.abort();
}

#[test]
fn pre_subcommand_flags_post_tree_overrides_conflicts_collision_and_default_cwd() {
    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();

    // Baseline: explicit post-`tree` apparent ASCII walk.
    let baseline = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "2",
        ],
        root,
    );
    assert_success(&baseline);
    let expected = stdout_str(&baseline);

    // Pre-subcommand shared flags forwarded into `tree`.
    let pre_flags = binary(cwd)
        .args([
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "tree",
            "--display-depth",
            "2",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&pre_flags);
    assert_eq!(stdout_str(&pre_flags), expected);

    // Post-`tree` flags override pre-subcommand shared flags.
    let overridden = binary(cwd)
        .args([
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "allocated",
            "--glyphs",
            "utf8",
            "tree",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "2",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&overridden);
    assert_eq!(stdout_str(&overridden), expected);

    // Cross-boundary conflict (`--server` before `tree` + `--index-file` after `tree`) exits 2.
    let conflict = binary(cwd)
        .args([
            "--server",
            "http://127.0.0.1:1",
            "tree",
            "--index-file",
            "foo.sqlite",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(
        conflict.status.code(),
        Some(2),
        "expected exit code 2 for cross-boundary conflict, got {conflict:?}"
    );
    assert!(conflict.stdout.is_empty());
    assert!(!conflict.stderr.is_empty());

    // Positional directory named `tree` with root-only `--age birth` runs the root map,
    // NOT the `tree` subcommand.
    let collision_parent = tempfile::tempdir().unwrap();
    let named_tree = collision_parent.path().join("tree");
    fs::create_dir(&named_tree).unwrap();
    write_sized_file(&named_tree.join("payload.bin"), 8_192, b'p', day_time(50)).unwrap();

    let collision = binary(cwd)
        .current_dir(collision_parent.path())
        .args([
            "--indexed=false",
            "--scan-method",
            "walk",
            "--age",
            "birth",
            "tree",
        ])
        .output()
        .unwrap();
    assert_success(&collision);
    let collision_text = stdout_str(&collision);
    assert!(
        !collision_text.contains("sort: size"),
        "expected root map output, not `tree` subcommand:\n{collision_text}"
    );
    assert!(
        collision_text.contains("payload.bin") || collision_text.contains("birth"),
        "expected root map output for directory named `tree`:\n{collision_text}"
    );

    // Default-`.` invocation (`zdirstat tree --indexed=false`) with `current_dir` at fixture root.
    let dot_out = binary(cwd)
        .current_dir(root)
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "1",
        ])
        .output()
        .unwrap();
    assert_success(&dot_out);
    let dot_text = stdout_str(&dot_out);
    assert!(dot_text.contains("sparse.bin"), "{dot_text}");
    assert!(dot_text.contains("archives/"), "{dot_text}");
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn normalized_tree_structure_preserves_pct_bars_and_nested_connectors() {
    let walk = "\
/tmp/workspace · apparent · sort: size · depth 4
4.2 MiB  100%  ████████████  workspace/
4.0 MiB   95%  ███████████▍  ├── sparse.bin
 12 KiB   <1%  ░░░░░░░░░░░░  ├── src/
 12 KiB   <1%  ░░░░░░░░░░░░  │   ├── core/
 12 KiB   <1%  ░░░░░░░░░░░░  │   │   └── deep/
 12 KiB   <1%  ░░░░░░░░░░░░  │   │       └── leaf.rs
    0 B    0%  ░░░░░░░░░░░░  │   └── original.rs (hardlink)
                             │   └── … 7 more
    0 B    0%  ░░░░░░░░░░░░  └── empty_dir/
";
    let mft = "\
/tmp/workspace · apparent · sort: size · depth 4 · partial coverage
4.2 MiB partial  100%  ████████████  workspace/
        4.0 MiB   95%  ███████████▍  ├── sparse.bin
 12 KiB partial   <1%  ░░░░░░░░░░░░  ├── src/
 12 KiB partial   <1%  ░░░░░░░░░░░░  │   ├── core/
 12 KiB partial   <1%  ░░░░░░░░░░░░  │   │   └── deep/
         12 KiB   <1%  ░░░░░░░░░░░░  │   │       └── leaf.rs
            0 B    0%  ░░░░░░░░░░░░  │   └── original.rs (hardlink)
                                     │   └── … 7 more
    0 B partial    0%  ░░░░░░░░░░░░  └── empty_dir/
";
    let norm_walk = normalized_tree_structure(walk);
    let norm_mft = normalized_tree_structure(mft);
    assert_eq!(norm_mft, norm_walk);
    assert_eq!(
        norm_walk.1[5],
        (
            "12 KiB".to_owned(),
            " <1%".to_owned(),
            "░░░░░░░░░░░░".to_owned(),
            "│   │       └── leaf.rs".to_owned(),
        )
    );
    assert_eq!(
        norm_walk.1[7],
        (
            String::new(),
            String::new(),
            String::new(),
            "│   └── … 7 more".to_owned(),
        )
    );
}

// ============================================================================
// 4. Windows MFT & cross-platform `--scan-method mft` paths
// ============================================================================

#[cfg(windows)]
#[test]
fn windows_mft_matches_walk_and_indexed_on_shared_fixture() {
    use zdirstat::scan::{NativeSnapshotProvider, ScanEvent};

    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();
    let db = fixture.temp.path().join("index.sqlite3");
    let _index = populate_index(root, &db);

    // Probe real MFT capability via NativeSnapshotProvider.scan_with_ntfs.
    let mut used_mft = false;
    let mft_snapshot = NativeSnapshotProvider
        .scan_with_ntfs(root, None, |event| {
            used_mft |= matches!(event, ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();

    let in_windows_ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && std::env::var("RUNNER_OS").as_deref() == Ok("Windows");
    if in_windows_ci {
        assert!(
            used_mft,
            "expected NTFS MFT provider on elevated Windows CI runner"
        );
    }

    let walk_snapshot = NativeSnapshotProvider
        .scan(root, None, |_| ControlFlow::Continue(()))
        .unwrap();
    assert_eq!(mft_snapshot.entries().len(), walk_snapshot.entries().len());

    let expected_apparent = fixture.expected_apparent_bytes();
    assert_eq!(
        walk_snapshot.root().subtree_bytes.apparent,
        Bytes::Known(expected_apparent)
    );
    match mft_snapshot.root().subtree_bytes.apparent {
        Bytes::Known(actual) | Bytes::Partial(actual) => {
            assert_eq!(actual, expected_apparent, "MFT root apparent mismatch");
        }
        Bytes::Unknown => panic!("MFT root apparent unexpectedly unknown"),
    }

    // Verify non-resident >= 4 KiB files match walk in both apparent AND allocated bytes.
    for rel in [
        "archives/pack.tar.gz",
        "assets/logo.png",
        "docs/guide.md",
        "src/core/deep/leaf.rs",
        "magic_img",
        "config.json",
        "sparse.bin",
    ] {
        let target = root.join(rel);
        let walk_entry = walk_snapshot
            .entries()
            .find(|entry| entry.path == target)
            .unwrap();
        let mft_entry = mft_snapshot
            .entries()
            .find(|entry| entry.path == target)
            .unwrap();
        assert_eq!(
            mft_entry.observed_bytes.apparent, walk_entry.observed_bytes.apparent,
            "apparent mismatch for {rel}"
        );
        assert_eq!(
            mft_entry.observed_bytes.allocated, walk_entry.observed_bytes.allocated,
            "allocated mismatch for non-resident file {rel}"
        );
    }

    // CLI parity: walk vs local SQLite index vs `--scan-method mft` (apparent).
    let walk_out = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "never",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&walk_out);
    let walk_text = stdout_str(&walk_out);

    let idx_out = run_tree_with_path(
        cwd,
        &[
            "--indexed",
            "--index-file",
            db.to_str().unwrap(),
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "never",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&idx_out);
    assert_eq!(stdout_str(&idx_out), walk_text);

    let mft_out = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "mft",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "never",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert!(
        mft_out.status.success(),
        "MFT CLI failed:\nstderr:\n{}",
        String::from_utf8_lossy(&mft_out.stderr)
    );
    let mft_stderr = String::from_utf8_lossy(&mft_out.stderr);
    let mft_text = stdout_str(&mft_out);
    assert_plain(&mft_text, false);

    if used_mft {
        assert!(
            !mft_stderr.contains("NTFS MFT fallback:"),
            "unexpected MFT fallback when probe succeeded:\n{mft_stderr}"
        );
        assert_eq!(
            normalized_tree_structure(&mft_text),
            normalized_tree_structure(&walk_text),
            "MFT tree structure/sizes differed from walk:\nMFT:\n{mft_text}\nWALK:\n{walk_text}"
        );
    } else {
        assert!(
            mft_stderr.is_empty() || mft_stderr.contains("NTFS MFT fallback:"),
            "unexpected stderr on local MFT fallback:\n{mft_stderr}"
        );
        assert_eq!(mft_text, walk_text);
    }

    // CLI allocated check on non-resident >= 4 KiB files (tolerating NTFS resident unknown/partial).
    let walk_alloc = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "allocated",
            "--glyphs",
            "ascii",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&walk_alloc);
    let mft_alloc = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "mft",
            "--metric",
            "allocated",
            "--glyphs",
            "ascii",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert!(
        mft_alloc.status.success(),
        "MFT allocated CLI failed:\n{}",
        String::from_utf8_lossy(&mft_alloc.stderr)
    );
    let walk_alloc_text = stdout_str(&walk_alloc);
    let mft_alloc_text = stdout_str(&mft_alloc);
    assert_plain(&mft_alloc_text, true);
    for file_name in [
        "pack.tar.gz",
        "logo.png",
        "guide.md",
        "leaf.rs",
        "magic_img",
        "config.json",
    ] {
        let walk_size = find_line(&walk_alloc_text, file_name)
            .split("  ")
            .find(|s| !s.is_empty())
            .unwrap()
            .trim();
        let mft_size = find_line(&mft_alloc_text, file_name)
            .split("  ")
            .find(|s| !s.is_empty())
            .unwrap()
            .trim()
            .trim_end_matches(" partial");
        assert_eq!(
            mft_size, walk_size,
            "allocated size mismatch for non-resident file {file_name}"
        );
    }
}

#[cfg(not(windows))]
#[test]
fn non_ntfs_local_mft_falls_back_cleanly_to_walk() {
    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();

    #[cfg(target_os = "linux")]
    {
        let fs_type = Command::new("stat")
            .args(["-f", "-c", "%T"])
            .arg(root)
            .output()
            .unwrap();
        let fs_name = String::from_utf8_lossy(&fs_type.stdout).to_lowercase();
        if fs_name.contains("fuse") || fs_name.contains("ntfs") {
            return;
        }
    }

    let walk = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&walk);

    let mft = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "mft",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert!(
        mft.status.success(),
        "non-NTFS --scan-method mft should fall back cleanly:\n{}",
        String::from_utf8_lossy(&mft.stderr)
    );
    assert_eq!(stdout_str(&mft), stdout_str(&walk));
}

#[cfg(target_os = "linux")]
#[test]
fn indexed_mft_without_matching_index_fails_without_silently_walking() {
    // SAFETY: geteuid has no arguments or side effects.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let fs_type = Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(temp.path())
        .output()
        .unwrap();
    let fs_name = String::from_utf8_lossy(&fs_type.stdout).to_lowercase();
    if fs_name.contains("fuse") || fs_name.contains("ntfs") {
        return;
    }

    let root = temp.path().join("root");
    let other = temp.path().join("other");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(root.join("file.txt"), b"old").unwrap();

    let dead_endpoint = dead_loopback_endpoint();
    let database = temp
        .path()
        .join("state-home/zdirstat/zdirstat/index.sqlite3");

    let run = |scope: &Path| {
        binary(temp.path())
            .env("ZDIRSTAT_ENDPOINT", &dead_endpoint)
            .args([
                "tree",
                "--indexed",
                "--scan-method",
                "mft",
                "--metric",
                "apparent",
                "--glyphs",
                "ascii",
            ])
            .arg(scope)
            .output()
            .unwrap()
    };

    // Without a matching local index on non-NTFS, fails with "cannot read local MFT"
    // and does NOT silently walk or create a database.
    let unavailable = run(&root);
    assert!(!unavailable.status.success(), "{unavailable:?}");
    assert!(unavailable.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&unavailable.stderr);
    assert!(
        stderr.contains("cannot read local MFT"),
        "expected 'cannot read local MFT' in stderr:\n{stderr}"
    );
    assert!(!database.exists(), "must not create a database on failure");

    // Once the matching database exists, `--indexed --scan-method mft` reads from it
    // while an unmatched sibling still fails with "cannot read local MFT".
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let _index = populate_index(&root, &database);
    fs::write(root.join("file.txt"), b"mutated contents").unwrap();

    let matched = run(&root);
    assert_success(&matched);
    assert!(find_line(&stdout_str(&matched), "file.txt").contains("3 B"));

    let unmatched = run(&other);
    assert!(!unmatched.status.success());
    assert!(
        String::from_utf8_lossy(&unmatched.stderr).contains("cannot read local MFT"),
        "{unmatched:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT"]
fn linux_mounted_ntfs_tree_matches_walk() {
    use zdirstat::scan::{NativeSnapshotProvider, ScanEvent};

    let mount = PathBuf::from(
        std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT")
            .expect("set ZDIRSTAT_NTFS_TEST_MOUNT to a mounted NTFS fixture"),
    );
    let root = mount.join("sample");
    let scratch = tempfile::tempdir().unwrap();

    let mut used_mft = false;
    let _snapshot = NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            used_mft |= matches!(event, ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(used_mft, "expected real NTFS MFT scan on mounted fixture");

    let walk = run_tree_with_path(
        scratch.path(),
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "4",
        ],
        &root,
    );
    assert_success(&walk);

    let mft = run_tree_with_path(
        scratch.path(),
        &[
            "--indexed=false",
            "--scan-method",
            "mft",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "4",
        ],
        &root,
    );
    assert!(
        mft.status.success(),
        "MFT tree failed:\n{}",
        String::from_utf8_lossy(&mft.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&mft.stderr).contains("NTFS MFT fallback:"),
        "mounted NTFS unexpectedly fell back:\n{}",
        String::from_utf8_lossy(&mft.stderr)
    );
    assert_eq!(
        normalized_tree_structure(&stdout_str(&mft)),
        normalized_tree_structure(&stdout_str(&walk))
    );
}

// ============================================================================
// 5. CLI presentation, colors, icons, --no-bars, invalid flags
// ============================================================================

#[test]
fn color_policies_no_color_and_colorschemes() {
    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();

    // `--color never` emits zero ANSI escapes.
    let never = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--color",
            "never",
            "--display-depth",
            "2",
        ],
        root,
    );
    assert_success(&never);
    let plain = stdout_str(&never);
    assert!(!plain.contains("\x1b["));

    // `NO_COLOR=1` with default `--color auto` emits zero ANSI escapes.
    let no_color = binary(cwd)
        .env("NO_COLOR", "1")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "2",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&no_color);
    let no_color_text = stdout_str(&no_color);
    assert!(!no_color_text.contains("\x1b["));
    assert_eq!(no_color_text, plain);

    // `--color always` overrides `NO_COLOR=1`, and dark vs light colorschemes produce
    // valid ANSI sequences that strip back to the exact same plain text.
    let dark = binary(cwd)
        .env("NO_COLOR", "1")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--color",
            "always",
            "--colorscheme",
            "dark",
            "--display-depth",
            "2",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&dark);
    let dark_text = stdout_str(&dark);
    assert!(
        dark_text.contains("\x1b["),
        "--color always must override NO_COLOR=1:\n{dark_text}"
    );
    assert_eq!(strip_ansi(&dark_text), plain);

    let light = binary(cwd)
        .env("NO_COLOR", "1")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--color",
            "always",
            "--colorscheme",
            "light",
            "--display-depth",
            "2",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&light);
    let light_text = stdout_str(&light);
    assert!(light_text.contains("\x1b["));
    assert_eq!(strip_ansi(&light_text), plain);
    assert_ne!(
        dark_text, light_text,
        "dark and light colorschemes should emit distinct ANSI styling"
    );

    // `--color always` placed before the `tree` subcommand also applies.
    let color_before = binary(cwd)
        .env("NO_COLOR", "1")
        .args([
            "--color",
            "always",
            "--colorscheme",
            "dark",
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "2",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&color_before);
    assert_eq!(stdout_str(&color_before), dark_text);
}

#[test]
fn icon_modes_across_utf8_and_ascii_and_no_bars() {
    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();

    // UTF-8 --icons auto and --icons always emit Unicode icons.
    for mode in ["auto", "always"] {
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--icons",
                mode,
                "--display-depth",
                "2",
            ],
            root,
        );
        assert_success(&out);
        let text = stdout_str(&out);
        assert!(text.contains("📂 ") && text.contains("📦 ") && text.contains("📷 magic_img"));
    }

    // UTF-8 --icons never omits all icons.
    let utf8_never = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "never",
            "--display-depth",
            "2",
        ],
        root,
    );
    assert_success(&utf8_never);
    let utf8_never_text = stdout_str(&utf8_never);
    for icon in ["📂", "📁", "📦", "📷", "📜", "📝", "🔧", "📄"] {
        assert!(
            !utf8_never_text.contains(icon),
            "unexpected icon {icon} with --icons never:\n{utf8_never_text}"
        );
    }

    // ASCII --icons auto and --icons never omit ASCII tags.
    for mode in ["auto", "never"] {
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                "ascii",
                "--icons",
                mode,
                "--display-depth",
                "2",
            ],
            root,
        );
        assert_success(&out);
        let text = stdout_str(&out);
        assert_plain(&text, true);
        for tag in ["[D]", "[C]", "[I]", "[Z]", "[G]", "[T]", "[F]"] {
            assert!(
                !text.contains(tag),
                "unexpected ASCII tag {tag} in mode={mode}:\n{text}"
            );
        }
    }

    // ASCII --icons always stays pure ASCII AND emits [D]/[C]/[I]/[Z]/[G]/[T] tags.
    let ascii_always = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--icons",
            "always",
            "--display-depth",
            "4",
        ],
        root,
    );
    assert_success(&ascii_always);
    let ascii_always_text = stdout_str(&ascii_always);
    assert_plain(&ascii_always_text, true);
    assert!(find_line(&ascii_always_text, "src/").contains("[D] src/"));
    assert!(find_line(&ascii_always_text, "leaf.rs").contains("[C] leaf.rs"));
    assert!(find_line(&ascii_always_text, "logo.png").contains("[I] logo.png"));
    assert!(find_line(&ascii_always_text, "magic_img").contains("[I] magic_img"));
    assert!(find_line(&ascii_always_text, "pack.tar.gz").contains("[Z] pack.tar.gz"));
    assert!(find_line(&ascii_always_text, "config.json").contains("[G] config.json"));
    assert!(find_line(&ascii_always_text, "guide.md").contains("[T] guide.md"));

    // `--no-bars` omits bars cleanly in both UTF-8 and ASCII modes.
    let utf8_with_bars = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "1",
        ],
        root,
    );
    let utf8_no_bars = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--no-bars",
            "--display-depth",
            "1",
        ],
        root,
    );
    assert_success(&utf8_with_bars);
    assert_success(&utf8_no_bars);
    let with_bars_text = stdout_str(&utf8_with_bars);
    let no_bars_text = stdout_str(&utf8_no_bars);
    assert!(with_bars_text.contains('█') && with_bars_text.contains('░'));
    assert!(!no_bars_text.contains('█') && !no_bars_text.contains('░'));
    assert!(no_bars_text.contains("100%") && no_bars_text.contains("sparse.bin"));

    let ascii_with_bars = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "1",
        ],
        root,
    );
    let ascii_no_bars = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--no-bars",
            "--display-depth",
            "1",
        ],
        root,
    );
    assert_success(&ascii_with_bars);
    assert_success(&ascii_no_bars);
    assert!(stdout_str(&ascii_with_bars).contains("############"));
    assert!(!stdout_str(&ascii_no_bars).contains("############"));
    assert!(!stdout_str(&ascii_no_bars).contains("------------"));
    assert!(stdout_str(&ascii_no_bars).contains("sparse.bin"));
}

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
fn eza_nerd_emoji_ascii_icon_modes_colors_and_env_override() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let raw_root = temp.path().join("repo_demo");
    fs::create_dir_all(raw_root.join(".git")).unwrap();
    fs::create_dir_all(raw_root.join("src")).unwrap();
    fs::create_dir_all(raw_root.join("empty_dir")).unwrap();

    write_sized_file(&raw_root.join(".git/HEAD"), 64, b'g', day_time(10)).unwrap();
    write_sized_file(&raw_root.join("src/main.rs"), 8_192, b'r', day_time(20)).unwrap();
    write_sized_file(&raw_root.join("Cargo.toml"), 6_144, b'c', day_time(30)).unwrap();
    write_sized_file(&raw_root.join("Dockerfile"), 5_120, b'd', day_time(35)).unwrap();
    write_sized_file(&raw_root.join("notes.md"), 4_096, b'm', day_time(40)).unwrap();
    write_png_file(&raw_root.join("logo.png"), 3_072, day_time(45)).unwrap();
    write_sized_file(&raw_root.join("release.tar.gz"), 2_048, b'z', day_time(50)).unwrap();
    write_png_file(&raw_root.join("magic_img"), 1_536, day_time(55)).unwrap();
    let root = dunce::canonicalize(&raw_root).unwrap();

    // --- `--icons nerd` in UTF-8 mode ---
    let nerd_out = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "nerd",
            "--display-depth",
            "3",
        ],
        &root,
    );
    assert_success(&nerd_out);
    let nerd_plain = stdout_str(&nerd_out);
    assert_plain(&nerd_plain, false);
    assert!(find_line(&nerd_plain, "repo_demo/").contains("\u{f115} repo_demo/"));
    assert!(find_line(&nerd_plain, ".git/").contains("\u{e5fb} .git/"));
    assert!(find_line(&nerd_plain, "src/").contains("\u{f08de} src/"));
    assert!(find_line(&nerd_plain, "empty_dir/").contains("\u{e5ff} empty_dir/"));
    assert!(find_line(&nerd_plain, "main.rs").contains("\u{e68b} main.rs"));
    assert!(find_line(&nerd_plain, "Cargo.toml").contains("\u{e68b} Cargo.toml"));
    assert!(find_line(&nerd_plain, "Dockerfile").contains("\u{e650} Dockerfile"));
    assert!(find_line(&nerd_plain, "notes.md").contains("\u{f48a} notes.md"));
    assert!(find_line(&nerd_plain, "logo.png").contains("\u{f1c5} logo.png"));
    assert!(find_line(&nerd_plain, "release.tar.gz").contains("\u{f410} release.tar.gz"));
    assert!(
        find_line(&nerd_plain, "magic_img").contains("\u{f1c5} magic_img"),
        "expected magic-probed PNG Nerd icon on extensionless file:\n{nerd_plain}"
    );

    // --- `--icons emoji` overrides ZDIRSTAT_ICONS=nerd ---
    let emoji_out = binary(cwd)
        .env("ZDIRSTAT_ICONS", "nerd")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "emoji",
            "--display-depth",
            "3",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert_success(&emoji_out);
    let emoji_text = stdout_str(&emoji_out);
    assert_plain(&emoji_text, false);
    assert!(find_line(&emoji_text, "src/").contains("📂 src/"));
    assert!(find_line(&emoji_text, "main.rs").contains("📜 main.rs"));
    assert!(find_line(&emoji_text, "magic_img").contains("📷 magic_img"));
    assert!(!emoji_text.contains('\u{e68b}') && !emoji_text.contains('\u{f1c5}'));

    // --- `--icons ascii` in UTF-8 mode uses UTF-8 connectors + ASCII tags ---
    let ascii_tag_out = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--icons",
            "ascii",
            "--display-depth",
            "3",
        ],
        &root,
    );
    assert_success(&ascii_tag_out);
    let ascii_tag_text = stdout_str(&ascii_tag_out);
    assert_plain(&ascii_tag_text, false);
    assert!(ascii_tag_text.contains("├── ") && ascii_tag_text.contains("└── "));
    assert!(find_line(&ascii_tag_text, "src/").contains("[D] src/"));
    assert!(find_line(&ascii_tag_text, "main.rs").contains("[C] main.rs"));
    assert!(find_line(&ascii_tag_text, "Cargo.toml").contains("[G] Cargo.toml"));
    assert!(find_line(&ascii_tag_text, "notes.md").contains("[T] notes.md"));
    assert!(find_line(&ascii_tag_text, "release.tar.gz").contains("[Z] release.tar.gz"));
    assert!(find_line(&ascii_tag_text, "magic_img").contains("[I] magic_img"));

    // --- `--icons nerd --color always --colorscheme dark|light`: distinct fg ANSI, ZERO bg SGR ---
    let mut styled_outputs = Vec::new();
    for scheme in ["dark", "light"] {
        let out = run_tree_with_path(
            cwd,
            &[
                "--indexed=false",
                "--scan-method",
                "walk",
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                "--icons",
                "nerd",
                "--color",
                "always",
                "--colorscheme",
                scheme,
                "--display-depth",
                "3",
            ],
            &root,
        );
        assert_success(&out);
        let text = stdout_str(&out);
        assert!(text.contains("\x1b["), "expected ANSI output for {scheme}");
        assert_no_bg_sgr_codes(&text);
        assert_eq!(
            strip_ansi(&text),
            nerd_plain,
            "stripped ANSI output must match plain --icons nerd for {scheme}"
        );
        assert!(
            find_line(&text, "main.rs").contains("\u{e68b}\x1b[0m main.rs"),
            "expected Nerd icon ANSI fg reset for {scheme}: {:?}",
            find_line(&text, "main.rs")
        );
        styled_outputs.push(text);
    }
    assert_ne!(
        styled_outputs[0], styled_outputs[1],
        "dark and light --icons nerd colorschemes must differ"
    );

    // --- `--glyphs ascii --icons nerd`: strictly pure ASCII fallback with tags ---
    let ascii_fallback = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--icons",
            "nerd",
            "--display-depth",
            "3",
        ],
        &root,
    );
    assert_success(&ascii_fallback);
    let ascii_fallback_text = stdout_str(&ascii_fallback);
    assert_plain(&ascii_fallback_text, true);
    assert!(find_line(&ascii_fallback_text, "src/").contains("[D] src/"));
    assert!(find_line(&ascii_fallback_text, "main.rs").contains("[C] main.rs"));
    assert!(find_line(&ascii_fallback_text, "magic_img").contains("[I] magic_img"));
    assert!(find_line(&ascii_fallback_text, "release.tar.gz").contains("[Z] release.tar.gz"));

    // --- `ZDIRSTAT_ICONS=nerd` selects Nerd Font icons under default `--icons auto` ---
    let env_nerd = binary(cwd)
        .env("ZDIRSTAT_ICONS", "nerd")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "3",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert_success(&env_nerd);
    assert_eq!(stdout_str(&env_nerd), nerd_plain);

    // --- `ZDIRSTAT_ICONS=ascii` selects ASCII tags under default `--icons auto` ---
    let env_ascii = binary(cwd)
        .env("ZDIRSTAT_ICONS", "ascii")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "3",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert_success(&env_ascii);
    assert_eq!(stdout_str(&env_ascii), ascii_tag_text);
}

#[test]
fn invalid_arguments_exit_with_code_2() {
    let temp = tempfile::tempdir().unwrap();
    for args in [
        vec!["--depth", "0"],
        vec!["--depth", "99"],
        vec!["--display-depth", "99"],
        vec!["--limit", "0"],
        vec!["--sort", "bogus"],
        vec!["--metric", "bogus"],
        vec!["--glyphs", "bogus"],
        vec!["--icons", "bogus"],
        vec!["--text", "--json"],
        vec!["--utf8", "--ascii"],
        vec!["--utf8", "--glyphs", "ascii"],
        vec!["--refresh-index"],
    ] {
        let output = run_tree(temp.path(), &args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit code 2 for args={args:?}, got {output:?}"
        );
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

// ============================================================================
// 6. Single file, .zip archive input, and Unix hostile/wide filenames
// ============================================================================

#[test]
fn single_regular_file_empty_dir_nonexistent_and_zip_archive_inputs() {
    let temp = tempfile::tempdir().unwrap();

    // --- Empty directory root ---
    let empty_dir = temp.path().join("empty_root");
    fs::create_dir(&empty_dir).unwrap();
    let empty_out = run_tree_with_path(
        temp.path(),
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
        ],
        &empty_dir,
    );
    assert_success(&empty_out);
    let empty_text = stdout_str(&empty_out);
    assert_plain(&empty_text, false);
    assert_eq!(empty_text.lines().count(), 2);
    let empty_row = empty_text.lines().nth(1).unwrap();
    assert!(
        empty_row.contains("0 B") && empty_row.contains("📁 empty_root/ (0)"),
        "unexpected empty-dir row: {empty_row}"
    );

    // --- Nonexistent path exits with code 1 and stderr diagnostic ---
    let missing = temp.path().join("does_not_exist");
    let missing_out = run_tree_with_path(
        temp.path(),
        &["--indexed=false", "--scan-method", "walk"],
        &missing,
    );
    assert_eq!(missing_out.status.code(), Some(1), "{missing_out:?}");
    assert!(missing_out.stdout.is_empty());
    assert!(!missing_out.stderr.is_empty());

    // --- Single regular file ---
    let single = temp.path().join("notes.txt");
    fs::write(&single, vec![b'n'; 2_048]).unwrap();
    let file_out = run_tree_with_path(
        temp.path(),
        &[
            "--indexed=false",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
        ],
        &single,
    );
    assert_success(&file_out);
    let file_text = stdout_str(&file_out);
    assert_plain(&file_text, false);
    assert_eq!(file_text.lines().count(), 2);
    let file_row = file_text.lines().nth(1).unwrap();
    assert!(
        file_row.contains("2.0 KiB") && file_row.contains("100%"),
        "unexpected single-file row: {file_row}\nfull output:\n{file_text}"
    );
    assert!(file_row.contains("📝 notes.txt"), "{file_row}");

    // --- `.zip` archive input (default `--metric allocated` auto-switches to apparent) ---
    let archive_path = temp.path().join("bundle.zip");
    let zip_bytes = create_zip_archive(&[
        (b"pkg/main.rs", &vec![b'r'; 4_096]),
        (b"pkg/pic.png", &vec![b'p'; 2_048]),
        (b"pkg/readme.md", &vec![b'm'; 1_024]),
    ]);
    fs::write(&archive_path, zip_bytes).unwrap();

    let zip_out = run_tree_with_path(
        temp.path(),
        &[
            "--indexed=false",
            "--glyphs",
            "utf8",
            "--display-depth",
            "3",
        ],
        &archive_path,
    );
    assert_success(&zip_out);
    let zip_text = stdout_str(&zip_out);
    assert_plain(&zip_text, false);
    assert!(
        zip_text
            .lines()
            .next()
            .unwrap()
            .contains("apparent (allocated unavailable)"),
        "archive header must report metric switch:\n{zip_text}"
    );
    assert!(zip_text.lines().nth(1).unwrap().contains("7.0 KiB"));
    assert!(find_line(&zip_text, "main.rs").contains("4.0 KiB"));
    assert!(find_line(&zip_text, "pic.png").contains("2.0 KiB"));
    assert!(find_line(&zip_text, "readme.md").contains("1.0 KiB"));
    // Default sort is size-asc: smallest first, biggest at the bottom.
    assert!(line_index(&zip_text, "readme.md") < line_index(&zip_text, "pic.png"));
    assert!(line_index(&zip_text, "pic.png") < line_index(&zip_text, "main.rs"));
}

#[cfg(unix)]
#[test]
fn hostile_control_chars_wide_unicode_and_non_utf8_filenames_are_safely_escaped() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("hostile_root");
    fs::create_dir(&root).unwrap();

    fs::write(root.join("界-e\u{301}.txt"), vec![b'w'; 4_096]).unwrap();
    fs::write(root.join("🚀-rocket.rs"), vec![b'r'; 3_072]).unwrap();
    fs::write(root.join("line\n\x1b[31m.txt"), vec![b'h'; 2_048]).unwrap();
    fs::write(root.join("bidi-\u{202e}txt.rs"), vec![b'b'; 1_024]).unwrap();

    let non_utf8_created = match fs::write(root.join(OsStr::from_bytes(b"raw-\xff.rs")), b"raw") {
        Ok(()) => true,
        // Filesystems such as macOS APFS or ZFS (`utf8only=on`) reject invalid UTF-8
        // filenames with EILSEQ.
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => false,
        Err(error) => panic!("failed to create non-UTF-8 test file: {error}"),
    };

    // UTF-8 mode: zero raw controls/bidi/ANSI, escaped controls visible, wide Unicode preserved.
    let utf8_out = run_tree_with_path(
        temp.path(),
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "utf8",
            "--display-depth",
            "2",
        ],
        &root,
    );
    assert_success(&utf8_out);
    let utf8_text = stdout_str(&utf8_out);
    assert_plain(&utf8_text, false);
    assert!(utf8_text.contains("界-e\u{301}.txt"), "{utf8_text}");
    assert!(utf8_text.contains("🚀-rocket.rs"), "{utf8_text}");
    assert!(utf8_text.contains(r"line\n\x1b[31m.txt"), "{utf8_text}");
    assert!(utf8_text.contains(r"bidi-\u{202e}txt.rs"), "{utf8_text}");
    if non_utf8_created {
        assert!(utf8_text.contains(r"raw-\xff.rs"), "{utf8_text}");
    }

    // ASCII mode: strictly pure ASCII (`is_ascii()`), all non-ASCII & controls escaped.
    let ascii_out = run_tree_with_path(
        temp.path(),
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--glyphs",
            "ascii",
            "--display-depth",
            "2",
        ],
        &root,
    );
    assert_success(&ascii_out);
    let ascii_text = stdout_str(&ascii_out);
    assert_plain(&ascii_text, true);
    assert!(ascii_text.contains(r"line\n\x1b[31m.txt"), "{ascii_text}");
    assert!(ascii_text.contains(r"bidi-\u{202e}txt.rs"), "{ascii_text}");
    if non_utf8_created {
        assert!(ascii_text.contains(r"raw-\xff.rs"), "{ascii_text}");
    }
}

// ============================================================================
// 7. Global --text/--json, --utf8/--ascii, --color, env vars, and config.toml
// ============================================================================

#[test]
fn global_text_json_utf8_ascii_color_env_and_config_flags() {
    use serde_json::Value;

    let fixture = TreeFixture::new();
    let root = fixture.root();
    let cwd = fixture.env_cwd();
    let db = fixture.temp.path().join("global.sqlite3");
    let _index = populate_index(root, &db);

    // 1. `zdirstat --json` and `zdirstat --text` on root command (walk & local index)
    let root_json = binary(cwd)
        .args([
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--json",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&root_json);
    let parsed_scan: Value = serde_json::from_str(&stdout_str(&root_json)).unwrap();
    assert_eq!(parsed_scan["kind"], "scan");
    assert_eq!(parsed_scan["effective_metric"], "apparent");
    assert!(parsed_scan["entries"].as_array().unwrap().len() >= 20);

    let idx_json = binary(cwd)
        .args([
            "--indexed",
            "--index-file",
            db.to_str().unwrap(),
            "--metric",
            "apparent",
            "--json",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&idx_json);
    let parsed_idx_scan: Value = serde_json::from_str(&stdout_str(&idx_json)).unwrap();
    assert_eq!(parsed_idx_scan["kind"], "scan");
    assert_eq!(parsed_idx_scan["effective_metric"], "apparent");

    // 2. `zdirstat tree --json` and `zdirstat --json tree`
    let tree_json = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--json",
        ],
        root,
    );
    assert_success(&tree_json);
    let parsed_tree: Value = serde_json::from_str(&stdout_str(&tree_json)).unwrap();
    assert_eq!(parsed_tree["kind"], "tree");
    assert_eq!(parsed_tree["sort"], "size-asc");
    assert_eq!(parsed_tree["max_depth"], 4);
    assert_eq!(parsed_tree["summarize"], false);
    let lines = parsed_tree["lines"].as_array().unwrap();
    assert_eq!(lines[0]["child_count"], 9);
    assert!(
        lines.iter().all(|row| row["kind"] == "entry"),
        "default summarize=false must emit zero more rows"
    );

    let inf_json = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--display-depth",
            "infinity",
            "--json",
        ],
        root,
    );
    assert_success(&inf_json);
    let parsed_inf: Value = serde_json::from_str(&stdout_str(&inf_json)).unwrap();
    assert_eq!(parsed_inf["max_depth"], "infinity");

    let pre_tree_json = binary(cwd)
        .args([
            "--json",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "tree",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&pre_tree_json);
    assert_eq!(stdout_str(&pre_tree_json), stdout_str(&tree_json));

    // 3. `zdirstat tree --summarize=true` selects biggest items and puts them at the bottom
    let summarized = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            "--utf8",
            "--display-depth",
            "2",
            "--summarize=true",
        ],
        root,
    );
    assert_success(&summarized);
    let sum_text = stdout_str(&summarized);
    assert!(
        sum_text.contains("… ") && sum_text.contains(" more"),
        "got:\n{sum_text}"
    );
    assert!(
        sum_text.contains("sparse.bin"),
        "biggest file must be kept:\n{sum_text}"
    );
    assert!(
        line_index(&sum_text, "… ") < line_index(&sum_text, "sparse.bin"),
        "omitted marker must appear above the largest item at the bottom:\n{sum_text}"
    );

    // 4. `zdirstat --volumes --json`, `zdirstat --view list --json`, `zdirstat cleanup --candidates --json`, `zdirstat config list --json/--text`
    let vol_json = binary(cwd).args(["--volumes", "--json"]).output().unwrap();
    assert_success(&vol_json);
    let parsed_vol: Value = serde_json::from_str(&stdout_str(&vol_json)).unwrap();
    assert_eq!(parsed_vol["kind"], "volumes");

    let view_json = binary(cwd)
        .args([
            "--view",
            "list",
            "--index-file",
            db.to_str().unwrap(),
            "--json",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&view_json);
    let parsed_view: Value = serde_json::from_str(&stdout_str(&view_json)).unwrap();
    assert!(parsed_view["hits"].is_array());

    let cand_json = binary(cwd)
        .args(["cleanup", "--candidates", "--json"])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&cand_json);
    let parsed_cand: Value = serde_json::from_str(&stdout_str(&cand_json)).unwrap();
    assert_eq!(parsed_cand["kind"], "candidates");

    let cfg_json = binary(cwd)
        .args(["config", "list", "--json"])
        .output()
        .unwrap();
    assert_success(&cfg_json);
    let parsed_cfg: Value = serde_json::from_str(&stdout_str(&cfg_json)).unwrap();
    assert!(parsed_cfg["settings"].is_array());

    // 5. `--utf8` and `--ascii` work on root, tree, and config, and conflict with each other.
    let root_ascii = binary(cwd)
        .args([
            "--indexed=false",
            "--scan-method",
            "walk",
            "--ascii",
            "--text",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&root_ascii);
    assert_plain(&stdout_str(&root_ascii), true);

    let tree_ascii = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--ascii",
            "--display-depth",
            "1",
        ],
        root,
    );
    assert_success(&tree_ascii);
    assert_plain(&stdout_str(&tree_ascii), true);

    let cfg_ascii = binary(cwd)
        .args(["config", "create", "--dry-run", "--ascii"])
        .output()
        .unwrap();
    assert_success(&cfg_ascii);
    assert_plain(&stdout_str(&cfg_ascii), true);

    for bad_args in [
        vec!["--text", "--json"],
        vec!["--utf8", "--ascii"],
        vec!["--tui", "--json"],
        vec!["--tui", "--text"],
        vec!["config", "list", "--text", "--json"],
        vec!["cleanup", "--candidates", "--text", "--json"],
    ] {
        let out = binary(cwd).args(&bad_args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit code 2 for {bad_args:?}, got {out:?}"
        );
    }

    // 6. Settings file (`config.toml`) + env vars + CLI override precedence!
    let custom_cfg = fixture.temp.path().join("custom-settings.toml");
    fs::write(
        &custom_cfg,
        r#"
output = "json"
color = "always"
colorscheme = "light"
glyphs = "ascii"
metric = "apparent"

[tree]
depth = "infinity"
displayDepth = 2
summarize = true
sort = "size"
bars = false
"#,
    )
    .unwrap();
    let cfg_str = custom_cfg.to_str().unwrap();

    // Config file sets output="json", metric="apparent", tree.depth="infinity", tree.displayDepth=2, tree.summarize=true, tree.sort="size".
    let from_cfg = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--config",
            cfg_str,
        ],
        root,
    );
    assert_success(&from_cfg);
    let parsed_from_cfg: Value = serde_json::from_str(&stdout_str(&from_cfg)).unwrap();
    assert_eq!(parsed_from_cfg["kind"], "tree");
    assert_eq!(parsed_from_cfg["effective_metric"], "apparent");
    assert_eq!(parsed_from_cfg["max_depth"], 2);
    assert_eq!(parsed_from_cfg["summarize"], true);
    assert_eq!(parsed_from_cfg["sort"], "size");

    // CLI `--text` overrides config `output = "json"`, and config `color = "always"` + `glyphs = "ascii"` + `tree.bars = false` apply!
    let cli_text_override = run_tree_with_path(
        cwd,
        &[
            "--indexed=false",
            "--scan-method",
            "walk",
            "--config",
            cfg_str,
            "--text",
        ],
        root,
    );
    assert_success(&cli_text_override);
    let styled_cfg_text = stdout_str(&cli_text_override);
    assert!(
        styled_cfg_text.contains("\x1b["),
        "config color=always must emit ANSI escapes:\n{styled_cfg_text}"
    );
    assert_no_bg_sgr_codes(&styled_cfg_text);
    let plain_cfg_text = strip_ansi(&styled_cfg_text);
    assert!(
        plain_cfg_text.is_ascii(),
        "config glyphs=ascii must stay ASCII:\n{plain_cfg_text}"
    );
    assert!(
        !plain_cfg_text.contains("####"),
        "config tree.bars=false must omit bars:\n{plain_cfg_text}"
    );
    assert!(plain_cfg_text.contains("... ") && plain_cfg_text.contains(" more"));

    // Process env overrides config file, and CLI overrides process env!
    let env_over_cfg = binary(cwd)
        .env("ZDIRSTAT_OUTPUT", "text")
        .env("ZDIRSTAT_COLOR", "never")
        .env("ZDIRSTAT_GLYPHS", "utf8")
        .env("ZDIRSTAT_SORT", "name")
        .env("ZDIRSTAT_SUMMARIZE", "false")
        .args([
            "tree",
            "--indexed=false",
            "--scan-method",
            "walk",
            "--config",
            cfg_str,
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&env_over_cfg);
    let env_text = stdout_str(&env_over_cfg);
    assert!(
        !env_text.contains("\x1b["),
        "ZDIRSTAT_COLOR=never must suppress ANSI"
    );
    assert!(env_text.contains(" · apparent · sort: name · depth 2"));
    assert!(
        !env_text.contains(" more"),
        "ZDIRSTAT_SUMMARIZE=false must disable truncation"
    );

    // CLI `--color=always --ascii --json` beats env vars!
    let cli_over_env = binary(cwd)
        .env("ZDIRSTAT_OUTPUT", "text")
        .env("ZDIRSTAT_COLOR", "never")
        .env("ZDIRSTAT_GLYPHS", "utf8")
        .args([
            "--indexed=false",
            "--scan-method",
            "walk",
            "--config",
            cfg_str,
            "--json",
        ])
        .arg(root)
        .output()
        .unwrap();
    assert_success(&cli_over_env);
    let parsed_cli_over_env: Value = serde_json::from_str(&stdout_str(&cli_over_env)).unwrap();
    assert_eq!(parsed_cli_over_env["kind"], "scan");
}
