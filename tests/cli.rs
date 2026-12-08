#[allow(dead_code)]
#[path = "support/disposable_tree.rs"]
mod disposable_tree;
#[allow(dead_code)]
#[path = "support/snapshot.rs"]
mod snapshot;

use std::{
    fs,
    io::{BufReader, Cursor},
    path::Path,
    process::{Command, Output},
    time::SystemTime,
};

use disposable_tree::DisposableTree;
use zdirstat::snapshot::SnapshotTimes;

fn zdirstat() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zdirstat"))
}

fn render(root: &Path) -> Command {
    let mut command = zdirstat();
    command.args(["render", "--scan"]).arg(root);
    command
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

fn assert_plain(text: &str, ascii: bool) {
    assert!(!ascii || text.is_ascii());
    assert!(text.chars().all(|ch| ch == '\n' || !ch.is_control()));
}

fn check_snapshot_time(value: &str, from: SystemTime, to: SystemTime) {
    let format = |time| {
        SnapshotTimes {
            started_at: time,
            finished_at: time,
            reference_at: time,
        }
        .format_reference_utc()
    };
    assert!(
        (format(from).as_str()..=format(to).as_str()).contains(&value),
        "{value}"
    );
}

fn check_text(
    text: &str,
    root: &Path,
    total: u64,
    from: SystemTime,
    glyphs: zdirstat::map::Glyphs,
) {
    use zdirstat::map::{Glyphs, escape_label};
    assert_plain(text, glyphs == Glyphs::Ascii);
    assert_eq!(
        text.lines().next().unwrap(),
        escape_label(root.as_os_str(), glyphs)
    );
    for expected in [
        format!("Apparent: {total} B"),
        "Area: apparent bytes".into(),
        "Coverage: complete".into(),
        match glyphs {
            Glyphs::Ascii => "Mtime: # <1d  : 1d-30d  . >30d  ? unknown",
            Glyphs::Utf8 => "Mtime: ▓ <1d  ▒ 1d-30d  ░ >30d  · unknown",
        }
        .into(),
    ] {
        assert!(text.contains(&expected), "{expected:?} missing from {text}");
    }
    let time = text
        .lines()
        .find_map(|line| line.strip_prefix("Snapshot time: "))
        .unwrap();
    check_snapshot_time(time, from, SystemTime::now());
}

#[test]
fn help_lists_working_commands_and_flags() {
    let root_help = zdirstat().arg("--help").output().unwrap();
    assert_success(&root_help);
    let help = String::from_utf8(root_help.stdout).unwrap();
    assert_plain(&help, true);
    for (name, flag) in [("render", "--output-file"), ("tui", "--no-mouse")] {
        assert!(help.contains(&format!("zdirstat {name} --scan .")));
        let command_help = zdirstat().args([name, "--help"]).output().unwrap();
        assert_success(&command_help);
        let help = String::from_utf8(command_help.stdout).unwrap();
        assert!(
            help.contains("--scan <PATH>") && help.contains(flag),
            "{help}"
        );
    }
}

#[test]
fn shared_native_tree_renders_through_stdout_text_and_decoded_png() {
    use zdirstat::map::Glyphs;

    let fixture = DisposableTree::new().unwrap();
    let root = fixture.root();
    let total = fixture.expected_file_bytes();
    let destination = tempfile::tempdir().unwrap();

    for (flag, glyphs) in [("ascii", Glyphs::Ascii), ("utf8", Glyphs::Utf8)] {
        let from = SystemTime::now();
        let stdout = render(&root)
            .args(["--metric", "apparent", "--glyphs", flag])
            .output()
            .unwrap();
        assert_success(&stdout);
        check_text(
            std::str::from_utf8(&stdout.stdout).unwrap(),
            &root,
            total,
            from,
            glyphs,
        );

        let path = destination.path().join(format!("{flag}.txt"));
        let text = render(&root)
            .args([
                "--metric", "apparent", "--glyphs", flag, "--color", "always", "--output",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert_success(&text);
        assert!(text.stdout.is_empty());
        check_text(
            &fs::read_to_string(path).unwrap(),
            &root,
            total,
            from,
            glyphs,
        );
    }

    for (name, extra, dimensions) in [
        ("light.PNG", &["--colorscheme", "light"][..], (1600, 1000)),
        (
            "mono",
            &[
                "--format", "png", "--color", "never", "--width", "640", "--height", "360",
            ],
            (640, 360),
        ),
    ] {
        let from = SystemTime::now();
        let path = destination.path().join(name);
        let output = render(&root)
            .args(["--metric", "apparent", "--output-file"])
            .arg(&path)
            .args(extra)
            .output()
            .unwrap();
        assert_success(&output);
        assert!(output.stdout.is_empty());
        let bytes = fs::read(path).unwrap();
        let mut reader = png::Decoder::new(BufReader::new(Cursor::new(bytes)))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height), dimensions);
        let field = |key| {
            info.utf8_text
                .iter()
                .find(|entry| entry.keyword == key)
                .unwrap()
                .get_text()
                .unwrap()
        };
        assert_eq!(field("Root"), root.to_str().unwrap().replace('\\', "\\\\"));
        assert_eq!(field("Total"), format!("Apparent bytes / {total} B"));
        assert_eq!(field("Coverage"), "Coverage: complete");
        assert_eq!(
            field("Modification age"),
            "Under 24h, 24h to 30d, Over 30d, Unknown"
        );
        check_snapshot_time(
            field("Snapshot time").trim_start_matches("Snapshot time: "),
            from,
            SystemTime::now(),
        );
        let all_gray = pixels
            .as_chunks::<3>()
            .0
            .iter()
            .all(|rgb| rgb[0] == rgb[1] && rgb[1] == rgb[2]);
        assert_eq!(all_gray, name == "mono");
    }
}

#[test]
fn forced_basic_ansi_and_empty_summary_are_available() {
    let fixture = DisposableTree::new().unwrap();
    let output = render(&fixture.root())
        .args(["--color", "always"])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_success(&output);
    assert!(output.stdout.windows(2).any(|pair| pair == b"\x1b["));

    let output = render(&fixture.empty_root())
        .args(["--glyphs", "ascii", "--color", "never"])
        .output()
        .unwrap();
    assert_success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_plain(&text, true);
    assert!(text.contains("no bytes to draw"));
    assert!(text.contains("Descendants: 0 files, 0 directories"));
}

#[test]
fn rejects_bad_requests_before_exporting() {
    let root = tempfile::tempdir().unwrap();
    let png = root.path().join("keep.png");
    fs::write(&png, "keep original").unwrap();

    for (args, error) in [
        (&["--metric", "compressed"][..], "compressed"),
        (&["--format", "jpeg"], "jpeg"),
        (&["--format", "png"], "requires --output-file"),
        (
            &["--output-file", png.to_str().unwrap(), "--format", "text"],
            "conflicts",
        ),
        (
            &["--output-file", png.to_str().unwrap(), "--width", "0"],
            "PNG",
        ),
        (
            &["--output-file", png.to_str().unwrap(), "--height", "9000"],
            "PNG",
        ),
        (&["--width", "600"], "apply to PNG"),
    ] {
        let output = render(root.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(error),
            "{output:?}"
        );
    }
    assert_eq!(fs::read_to_string(png).unwrap(), "keep original");

    let output = render(root.path())
        .arg("--output-file")
        .arg(root.path().join("mystery.jpeg"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported output extension"));
    let output = render(root.path())
        .args(["--format", "png", "--output-file"])
        .arg(root.path().join("contradiction.jpg"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported output extension"));
    assert!(!root.path().join("contradiction.jpg").exists());

    let output = render(root.path())
        .args(["--metric", "hostile\n\x1b[31m"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error = std::str::from_utf8(&output.stderr).unwrap();
    assert_plain(error, true);
    assert!(error.contains(r"hostile\n\u{1b}[31m"), "{error}");
}

#[test]
fn invalid_roots_and_failed_publication_report_stderr_only() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, "not a directory").unwrap();
    for root in [temp.path().join("missing"), file] {
        for name in ["render", "tui"] {
            let output = zdirstat()
                .args([name, "--scan"])
                .arg(&root)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("{name} --scan")));
        }
    }
    for ext in ["txt", "png"] {
        let output = temp.path().join(format!("existing.{ext}"));
        fs::create_dir(&output).unwrap();
        let result = render(temp.path())
            .arg("--output-file")
            .arg(&output)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(result.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains(output.file_name().unwrap().to_str().unwrap())
        );
        assert!(output.is_dir());
        let missing = temp.path().join("missing").join(format!("map.{ext}"));
        let failure = render(temp.path())
            .arg("--output-file")
            .arg(&missing)
            .output()
            .unwrap();
        assert_eq!(failure.status.code(), Some(1), "{failure:?}");
        assert!(failure.stdout.is_empty() && !missing.exists());
    }
    let redirected = zdirstat()
        .args(["tui", "--scan"])
        .arg(temp.path())
        .output()
        .unwrap();
    assert_eq!(redirected.status.code(), Some(1));
    assert!(redirected.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&redirected.stderr).contains("requires an interactive terminal")
    );
}

#[cfg(unix)]
#[test]
fn scan_and_text_destination_keep_native_path_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp
        .path()
        .join(std::ffi::OsStr::from_bytes(b"root with spaces-\xff"));
    let destination = temp
        .path()
        .join(std::ffi::OsStr::from_bytes(b"result-\xfe.txt"));
    match fs::create_dir(&root) {
        Ok(()) => {}
        // APFS can reject names with invalid UTF-8 before the scanner runs.
        #[cfg(target_os = "macos")]
        Err(error) if error.raw_os_error() == Some(92) => {
            eprintln!("filesystem rejected a non-UTF-8 filename: {error}");
            return;
        }
        Err(error) => panic!("could not create the non-UTF-8 test root: {error}"),
    }
    fs::write(root.join("file"), b"contents").unwrap();
    let output = render(&root)
        .args(["--glyphs", "ascii", "--output-file"])
        .arg(&destination)
        .output()
        .unwrap();
    assert_success(&output);
    assert!(output.stdout.is_empty());
    let text = fs::read_to_string(destination).unwrap();
    assert_plain(&text, true);
    assert!(
        text.lines()
            .next()
            .unwrap()
            .ends_with(r"root with spaces-\xff")
    );
    assert!(text.contains("Apparent: 8 B"));
}

#[cfg(unix)]
#[test]
fn failed_png_escapes_hostile_destination_in_diagnostics() {
    use std::os::unix::ffi::OsStrExt;

    let root = tempfile::tempdir().unwrap();
    let path = root
        .path()
        .join(std::ffi::OsStr::from_bytes(b"bad\n\x1b[31m-\xff"))
        .join("output.png");
    let output = render(root.path())
        .arg("--output-file")
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert_plain(stderr, false);
    assert_eq!(stderr.lines().count(), 1);
    assert!(stderr.contains(r"bad\n\u{1b}[31m-\xFF"), "{stderr}");
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn unreadable_subtree_keeps_partial_data_and_warns_on_stderr() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = DisposableTree::new().unwrap();
    let root = fixture.root();
    let blocked = root.join("mixed");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::read_dir(&blocked).is_err();
    let output = render(&root).args(["--glyphs", "ascii"]).output();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    if !denied {
        eprintln!("permission-denial check skipped: this process can read mode-000 directories");
        return;
    }
    let output = output.unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_plain(&text, true);
    assert!(text.contains("Coverage: partial"), "{text}");
    let warning = String::from_utf8(output.stderr).unwrap();
    assert!(
        warning.contains("partial coverage") && warning.contains("mixed"),
        "{warning}"
    );
}
