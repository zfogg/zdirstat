#[allow(dead_code)]
#[path = "support/disposable_tree.rs"]
mod disposable_tree;
#[allow(dead_code)]
#[path = "support/snapshot.rs"]
mod snapshot;
#[allow(dead_code)]
#[path = "support/test_port.rs"]
mod test_port;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/windows_security.rs"]
mod windows_security;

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
    let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    test_port::configure_command(&mut command);
    command
}

#[test]
fn foreground_indexer_records_its_startup_diagnostic() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"fixture").unwrap();
    let mut command = zdirstat();
    command
        .args(["index", "--scan-method", "walk", "--root"])
        .arg(&root)
        .arg("--data-dir")
        .arg(temp.path().join("data"))
        .env("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND", "100")
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("TEMP", temp.path())
        .env("TMP", temp.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();
    let pid = child.id();
    #[cfg(windows)]
    let log = temp.path().join("zdirstat").join(format!("cli.{pid}.log"));
    #[cfg(not(windows))]
    let log = temp
        .path()
        .join("state/zdirstat/logs")
        .join(format!("cli.{pid}.log"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut text = String::new();
    while std::time::Instant::now() < deadline {
        text = fs::read_to_string(&log).unwrap_or_default();
        if text.contains("diagnostic: zdirstat indexing") || child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    assert!(text.contains("diagnostic: zdirstat indexing"), "{text}");
    assert!(text.contains("database"), "{text}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("zdirstat indexing"));
}

#[cfg(windows)]
#[test]
fn local_cli_and_tui_write_pid_named_logs_to_user_temp() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"fixture").unwrap();
    for (label, tui) in [("cli", false), ("tui", true)] {
        let mut command = zdirstat();
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command.env("TEMP", temp.path()).env("TMP", temp.path());
        command.args(["--indexed=false", "--scan-method=walk"]);
        if tui {
            command.arg("--tui");
        }
        let child = command.arg(&root).spawn().unwrap();
        let pid = child.id();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.success(), !tui);
        let path = temp
            .path()
            .join("zdirstat")
            .join(format!("{label}.{pid}.log"));
        let log = fs::read_to_string(path).unwrap();
        assert!(log.contains("started:"), "{log}");
        assert!(
            log.contains(if tui {
                "completed: failure"
            } else {
                "completed: success"
            }),
            "{log}"
        );
    }
}

#[test]
fn foreground_indexers_reject_an_invalid_rate_before_creating_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    for (command, extra) in [("index", None), ("server", Some("--index"))] {
        let state = temp.path().join(command);
        let mut process = zdirstat();
        process.arg(command);
        if let Some(flag) = extra {
            process.arg(flag);
        }
        let output = process
            .arg("--root")
            .arg(&root)
            .arg("--data-dir")
            .arg(&state)
            .current_dir(temp.path())
            .env("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND", "0")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("must be a positive integer"),
            "{output:?}"
        );
        assert!(!state.exists(), "invalid rate created index state");
    }
}

fn render(root: &Path) -> Command {
    let mut command = zdirstat();
    // Rendering acceptance checks use the deterministic walk provider, even
    // when the test process has permission to read a live NTFS volume.
    command
        .args(["--indexed=false", "--scan-method=walk"])
        .arg(root);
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
    use zdirstat::map::Glyphs;
    assert_plain(text, glyphs == Glyphs::Ascii);
    assert_eq!(
        text.lines().next().unwrap(),
        format!(
            "Root: {}",
            zdirstat::util::format::display_path(root, glyphs)
        )
    );
    for expected in [
        format!(
            "Apparent: {}",
            zdirstat::util::format::format_pretty_bytes(
                total.into(),
                zdirstat::util::format::ByteUnits::Iec
            )
        ),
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
fn help_lists_positional_commands_and_flags() {
    let root_help = zdirstat().arg("--help").output().unwrap();
    assert_success(&root_help);
    let help = String::from_utf8(root_help.stdout).unwrap();
    assert_plain(&help, true);
    for expected in [
        "[PATH]",
        "zdirstat .",
        "zdirstat --tui ~/src",
        "--output-file",
        "--age",
        "--no-mouse",
        "--scan-method",
        "--vim-bindings[=<true|false>]",
        "capped at 20",
        "[default: 20]",
    ] {
        assert!(help.contains(expected), "{help}");
    }
    assert!(!help.contains("--ntfs-mft"), "{help}");
}

#[test]
fn scan_method_accepts_walk_and_mft() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("one.txt"), b"hello").unwrap();
    for flag in ["--scan-method=walk", "--scan-method=mft"] {
        let result = zdirstat()
            .arg("--indexed=false")
            .arg(flag)
            .arg(temp.path())
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        if flag == "--scan-method=walk" {
            assert!(result.stderr.is_empty(), "{result:?}");
            assert!(
                stdout.lines().any(|line| line == "Coverage: complete"),
                "{result:?}"
            );
            assert!(
                stdout.lines().any(|line| line == "Apparent: 5 B"),
                "{result:?}"
            );
        } else if stderr.is_empty() || stderr.contains("NTFS MFT fallback:") {
            assert!(
                stdout.lines().any(|line| line == "Coverage: complete"),
                "{result:?}"
            );
            assert!(
                stdout.lines().any(|line| line == "Apparent: 5 B"),
                "{result:?}"
            );
        } else {
            assert!(stderr.contains("has partial coverage"), "{result:?}");
            assert!(
                stderr.contains("NTFS scan is provisional: journal continuity was not verified"),
                "{result:?}"
            );
            assert!(
                stdout.lines().any(|line| line == "Coverage: partial"),
                "{result:?}"
            );
            let changed_during_scan =
                stderr.contains("NTFS MFT records changed or could not be inspected completely");
            let has_partial_apparent = stdout.lines().any(|line| line == "Apparent: 5+ B");
            assert!(
                has_partial_apparent
                    || (changed_during_scan
                        && stdout.lines().any(|line| line == "Apparent: unknown")),
                "{result:?}"
            );
            if has_partial_apparent {
                assert!(
                    stdout
                        .lines()
                        .any(|line| line == "Age evidence coverage: partial"),
                    "{result:?}"
                );
            }
        }
    }
    let invalid = zdirstat()
        .arg("--scan-method=stat")
        .arg(temp.path())
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
}

#[cfg(windows)]
#[test]
fn elevated_windows_mft_reports_partial_coverage_and_unverified_journal_continuity() {
    use std::ops::ControlFlow;
    use zdirstat::{
        scan::{NativeSnapshotProvider, ScanEvent},
        snapshot::{Bytes, Coverage, EntryKind},
    };

    let in_windows_ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && std::env::var("RUNNER_OS").as_deref() == Ok("Windows");
    if !in_windows_ci && !zdirstat::util::elevation::is_elevated().unwrap() {
        eprintln!(
            "skipped: live NTFS MFT partial-coverage check requires an elevated Windows token"
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("one.txt"), b"hello").unwrap();
    fs::write(sub.join("two.txt"), b"worlds").unwrap();
    if !in_windows_ci && !zdirstat::scan::ntfs::is_ntfs_path(&root) {
        eprintln!("skipped: temporary fixture is not on an NTFS volume");
        return;
    }

    let mut used_mft = false;
    let snapshot = NativeSnapshotProvider
        .scan_with_ntfs(&root, None, |event| {
            used_mft |= matches!(event, ScanEvent::Provider("ntfs-mft"));
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(
        used_mft,
        "expected live NTFS MFT provider on elevated Windows runner"
    );
    assert_eq!(snapshot.root().coverage, Coverage::Partial);
    for entry in snapshot.entries() {
        if entry.kind == EntryKind::Directory {
            assert_eq!(
                entry.coverage,
                Coverage::Partial,
                "directory {:?} should be partial without journal continuity",
                entry.path
            );
        }
    }
    assert!(
        snapshot.issues().iter().any(|issue| {
            issue.kind == std::io::ErrorKind::Unsupported
                && issue.message == "NTFS scan is provisional: journal continuity was not verified"
        }),
        "missing unverified journal-continuity issue: {:?}",
        snapshot.issues()
    );
    let snapshot_incomplete = snapshot
        .issues()
        .iter()
        .any(|issue| issue.message.contains("NTFS MFT records changed"));
    match snapshot.root().subtree_bytes.apparent {
        Bytes::Partial(11) => {}
        Bytes::Unknown if snapshot_incomplete => {}
        other => panic!("unexpected MFT apparent total: {other:?}"),
    }

    let output = zdirstat()
        .args(["--indexed=false", "--scan-method=mft"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("NTFS MFT fallback:"),
        "expected live MFT scan without walk fallback: {output:?}"
    );
    assert!(stderr.contains("has partial coverage"), "{output:?}");
    assert!(
        stderr.contains("NTFS scan is provisional: journal continuity was not verified"),
        "{output:?}"
    );
    assert!(
        stdout.lines().any(|line| line == "Coverage: partial"),
        "{output:?}"
    );
    let cli_incomplete =
        stderr.contains("NTFS MFT records changed or could not be inspected completely");
    let has_partial_apparent = stdout.lines().any(|line| line == "Apparent: 11+ B");
    assert!(
        has_partial_apparent
            || (cli_incomplete && stdout.lines().any(|line| line == "Apparent: unknown")),
        "{output:?}"
    );
    if has_partial_apparent {
        assert!(
            stdout
                .lines()
                .any(|line| line == "Age evidence coverage: partial"),
            "{output:?}"
        );
    }
}

#[test]
fn managed_commands_expose_the_same_scan_methods() {
    for command in ["server", "daemon"] {
        let help = zdirstat().args([command, "--help"]).output().unwrap();
        assert_success(&help);
        let help = String::from_utf8(help.stdout).unwrap();
        assert!(help.contains("--scan-method"), "{help}");
        assert!(!help.contains("--ntfs-mft"), "{help}");
        for invalid in ["--scan-method=stat", "--ntfs-mft"] {
            let output = zdirstat().args([command, invalid]).output().unwrap();
            assert_eq!(output.status.code(), Some(2), "{command} {invalid}");
        }
    }
}

#[test]
fn vim_flags_accept_bare_and_explicit_values_without_consuming_path() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("tree")).unwrap();
    for flag in [
        "--vim-bindings",
        "--vim-bindings=true",
        "--vim-bindings=false",
        "--vim-keys",
        "--vim-keys=false",
    ] {
        let result = zdirstat()
            .current_dir(temp.path())
            .env("PROGRAMDATA", temp.path().join("programdata"))
            .args(["--tui", flag, "tree"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{flag}: {error}");
        assert!(error.contains("interactive terminal"), "{flag}: {error}");
    }
    for args in [
        vec!["--vim-bindings"],
        vec!["--tui", "--vim-bindings=maybe"],
    ] {
        let result = zdirstat()
            .current_dir(temp.path())
            .env("PROGRAMDATA", temp.path().join("programdata"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn resolves_working_directory_home_and_native_positional_paths() {
    use zdirstat::{map::Glyphs, util::format::display_path};

    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("path with spaces");
    let dash = temp.path().join("-dash");
    let render_name = temp.path().join("render");
    for dir in [&child, &dash, &render_name] {
        fs::create_dir(dir).unwrap();
    }
    let home_variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    // Path-resolution fixtures use the deterministic walk provider so an
    // elevated Windows runner does not select a provisional live MFT scan.
    let cases = [
        (vec!["--scan-method=walk"], temp.path()),
        (vec!["--scan-method=walk", "."], temp.path()),
        (vec!["--scan-method=walk", "~"], temp.path()),
        (
            vec!["--scan-method=walk", "~/path with spaces"],
            child.as_path(),
        ),
        (
            vec!["--scan-method=walk", "path with spaces"],
            child.as_path(),
        ),
        (
            vec!["--scan-method=walk", child.to_str().unwrap()],
            child.as_path(),
        ),
        (vec!["--scan-method=walk", "--", "-dash"], dash.as_path()),
        (vec!["--scan-method=walk", "render"], render_name.as_path()),
        (
            vec!["render", "--scan-method=walk", "--scan", "path with spaces"],
            child.as_path(),
        ),
    ];
    let fixture_home = fs::canonicalize(temp.path()).unwrap();
    for (args, expected) in cases {
        let output = zdirstat()
            .current_dir(temp.path())
            .env(home_variable, temp.path())
            .env("HOME", temp.path())
            .args(&args)
            .output()
            .unwrap();
        assert_success(&output);
        let output = String::from_utf8(output.stdout).unwrap();
        let expected = fs::canonicalize(expected).unwrap();
        let expected = Path::new("~").join(expected.strip_prefix(&fixture_home).unwrap());
        assert_eq!(
            output.lines().next(),
            Some(format!("Root: {}", display_path(&expected, Glyphs::Utf8)).as_str()),
            "{args:?}"
        );
    }
    #[cfg(windows)]
    {
        let output = zdirstat()
            .current_dir(temp.path())
            .env(home_variable, temp.path())
            .env("HOME", temp.path())
            .args(["--scan-method=walk", r"~\path with spaces"])
            .output()
            .unwrap();
        assert_success(&output);
        let expected = fs::canonicalize(child).unwrap();
        let expected = Path::new("~").join(expected.strip_prefix(&fixture_home).unwrap());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout.lines().next(),
            Some(format!("Root: {}", display_path(&expected, Glyphs::Utf8)).as_str())
        );
    }
}

#[cfg(unix)]
#[test]
fn canonical_scan_path_abbreviates_symlinked_home() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let alias = temp.path().join("home-alias");
    fs::create_dir(&home).unwrap();
    fs::create_dir(home.join("child")).unwrap();
    symlink(&home, &alias).unwrap();
    let output = zdirstat()
        .current_dir(temp.path())
        .env("HOME", &alias)
        .arg("--scan-method=walk")
        .arg(home.join("child"))
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().lines().next(),
        Some("Root: ~/child")
    );
}

#[test]
fn tui_accepts_either_flag_order_and_the_compatibility_form() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("other")).unwrap();
    for args in [
        &["--tui", "."][..],
        &[".", "--tui"],
        &["--tui"],
        &["tui", "--scan", "."],
        &["--tui", "--fps", "24"],
        &["--tui", "--scan-method=walk", "--root", "."],
        &[
            "--tui",
            "--scan-method=walk",
            "--root",
            ".",
            "--root",
            "other",
        ],
    ] {
        let output = zdirstat()
            .current_dir(temp.path())
            .env("PROGRAMDATA", temp.path().join("programdata"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("requires an interactive terminal"),
            "{args:?}: {output:?}"
        );
    }
    let output = zdirstat()
        .current_dir(temp.path())
        .env("PROGRAMDATA", temp.path().join("programdata"))
        .args(["--tui", "--output-file", "out.txt"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!temp.path().join("out.txt").exists());
    for args in [
        &["--tui", "--fps", "0"][..],
        &["--fps", "24"],
        &["--tui", "--refresh-index"],
        &["--server", "localhost", "--index-file", "other"],
        &["--trust-local-cleanup-index"],
        &["--tui", "--trust-local-cleanup-index"],
        &["--indexed", "--trust-local-cleanup-index"],
        &["--trust-local-cleanup-root", "."],
        &["--tui", "--trust-local-cleanup-root", "."],
        &["--indexed", "--trust-local-cleanup-root", "."],
        &["--root", "."][..],
        &["--tui", ".", "--root", "other"],
        &["--tui", "--indexed", "--root", "other"],
    ] {
        let output = zdirstat()
            .current_dir(temp.path())
            .env("PROGRAMDATA", temp.path().join("programdata"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
    }
}

#[test]
fn shared_native_tree_renders_through_stdout_text_and_decoded_png() {
    use zdirstat::map::Glyphs;

    let fixture = DisposableTree::new().unwrap();
    let root = fs::canonicalize(fixture.root()).unwrap();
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
fn birth_age_renders_through_stdout_plain_text_and_png() {
    let directory = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let file = directory.path().join("future.dat");
    fs::write(&file, [1; 4096]).unwrap();
    // APFS can move birth time backwards when mtime is backdated.
    // A future mtime gives a distinct band without rewriting birth time.
    let future = SystemTime::now() + std::time::Duration::from_secs(2 * 86_400);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(future)
        .unwrap();
    let expected_birth = if fs::metadata(&file).unwrap().created().is_ok() {
        '#'
    } else {
        '?'
    };
    let output = |source| {
        let output = render(directory.path())
            .args([
                "--age", source, "--glyphs", "ascii", "--metric", "apparent", "--color", "never",
            ])
            .output()
            .unwrap();
        assert_success(&output);
        String::from_utf8(output.stdout).unwrap()
    };
    let modification = output("mtime");
    let birth = output("birth");
    for text in [&modification, &birth] {
        assert_plain(text, true);
        assert!(text.contains("Apparent: 4.0 KiB"));
    }
    assert!(modification.contains("Newest indexed file modification"));
    assert!(birth.contains("Earliest known descendant creation"));
    assert!(birth.contains("Birth: # <1d"));
    let interior = |text: &str, symbol: char| {
        text.lines()
            .any(|line| line.starts_with('|') && line.contains(&symbol.to_string().repeat(5)))
    };
    assert!(interior(&modification, '?'));
    assert!(interior(&birth, expected_birth));
    assert_eq!(interior(&birth, '?'), expected_birth == '?');

    let text_path = destination.path().join("birth.txt");
    assert_success(
        &render(directory.path())
            .args([
                "--age=birth",
                "--glyphs=ascii",
                "--metric=apparent",
                "--color=always",
                "--output-file",
            ])
            .arg(&text_path)
            .output()
            .unwrap(),
    );
    let text = fs::read_to_string(text_path).unwrap();
    assert_plain(&text, true);
    assert!(text.contains("Birth:"));
    assert!(interior(&text, expected_birth));

    let image = |source, legend| {
        let path = destination.path().join(format!("{source}.png"));
        assert_success(
            &render(directory.path())
                .args([
                    "--age",
                    source,
                    "--metric=apparent",
                    "--color=never",
                    "--width=640",
                    "--height=360",
                    "--output-file",
                ])
                .arg(&path)
                .output()
                .unwrap(),
        );
        let mut reader = png::Decoder::new(BufReader::new(fs::File::open(path).unwrap()))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        let field = |key| {
            reader
                .info()
                .utf8_text
                .iter()
                .find(|entry| entry.keyword == key)
                .unwrap()
                .get_text()
                .unwrap()
        };
        assert_eq!(field(legend), "Under 24h, 24h to 30d, Over 30d, Unknown");
        assert_eq!(field("Total"), "Apparent bytes / 4096 B");
        pixels
    };
    let mtime_pixels = image("mtime", "Modification age");
    let birth_pixels = image("birth", "Creation age");
    let rows = |first: usize, last: usize| (first * 640 * 3)..(last * 640 * 3);
    assert_eq!(&mtime_pixels[rows(85, 250)], &birth_pixels[rows(85, 250)]);
    assert_eq!(
        mtime_pixels[rows(268, 275)] == birth_pixels[rows(268, 275)],
        expected_birth == '?'
    );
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
        (&["--age", "ctime"], "ctime"),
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
    for (root, expected_error) in [
        (temp.path().join("missing"), "resolve"),
        (file, "expected a directory or a supported archive"),
    ] {
        for tui in [false, true] {
            let mut command = zdirstat();
            if tui {
                command.arg("--tui");
            }
            let output = command.arg(&root).output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stdout.is_empty());
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains(expected_error)
                    && error.contains(root.file_name().unwrap().to_str().unwrap()),
                "{error}"
            );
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
    assert!(
        stderr.contains(r"bad\n\u{1b}[31m-\xff") || stderr.contains(r"bad\n\u{1b}[31m-\xFF"),
        "{stderr}"
    );
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn non_elevated_process_rejects_resolved_filesystem_root() {
    use std::os::unix::fs::symlink;

    // SAFETY: geteuid only reads the process credentials.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("non-elevated root check requires a non-root process");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let alias = temp.path().join("root alias");
    symlink("/", &alias).unwrap();
    for root in [Path::new("/"), alias.as_path()] {
        let output = render(root).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("scan \"/\"")
                && error.contains("already elevated")
                && error.contains("sudo"),
            "{error}"
        );
    }
}

#[test]
fn follows_explicit_directory_alias_and_keeps_nested_link_boundary() {
    let tree = tempfile::tempdir().unwrap();
    let root = tree.path().join("target");
    let outside = tree.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(root.join("visible"), b"map").unwrap();
    fs::write(outside.join("outside payload"), b"excluded payload").unwrap();
    let alias = tree.path().join("root alias");
    let nested = root.join("nested alias");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        std::os::unix::fs::symlink(&outside, &nested).unwrap();
    }
    #[cfg(windows)]
    {
        for (alias, target) in [(&alias, &root), (&nested, &outside)] {
            let create = Command::new("cmd")
                .current_dir(tree.path())
                .args(["/D", "/C", "mklink", "/J"])
                .arg(alias)
                .arg(target)
                .output()
                .unwrap();
            if !create.status.success() {
                eprintln!("junction creation unavailable: {create:?}");
                return;
            }
        }
    }

    let start = SystemTime::now();
    let output = render(&alias)
        .args(["--metric", "apparent", "--glyphs", "ascii"])
        .output()
        .unwrap();
    assert_success(&output);
    check_text(
        std::str::from_utf8(&output.stdout).unwrap(),
        &fs::canonicalize(root).unwrap(),
        3,
        start,
        zdirstat::map::Glyphs::Ascii,
    );
}

fn assert_foreground_denied(root: &Path, denied_path: &Path) {
    let dest = tempfile::tempdir().unwrap();
    for file in ["protected.txt", "new.png"] {
        let export = dest.path().join(file);
        if file.ends_with(".txt") {
            fs::write(&export, b"existing result").unwrap();
        }
        let result = render(root)
            .env("PROGRAMDATA", dest.path().join("programdata"))
            .env("APPDATA", dest.path().join("appdata"))
            .arg("--output-file")
            .arg(&export)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(result.stdout.is_empty());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            error.contains("permission denied")
                && error.contains(denied_path.file_name().unwrap().to_str().unwrap()),
            "{error}"
        );
        if file.ends_with(".txt") {
            assert_eq!(fs::read(&export).unwrap(), b"existing result");
        } else {
            assert!(!export.exists());
        }
    }
    for args in [&[][..], &["--tui"]] {
        let result = render(root)
            .env("PROGRAMDATA", dest.path().join("programdata"))
            .env("APPDATA", dest.path().join("appdata"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(result.stdout.is_empty());
        let error = String::from_utf8_lossy(&result.stderr);
        if args.is_empty() {
            assert!(
                error.contains("permission denied")
                    && error.contains(denied_path.file_name().unwrap().to_str().unwrap()),
                "{error}"
            );
        } else {
            // The TUI opens before starting its asynchronous scan; this child has no terminal.
            assert!(
                error.contains("requires an interactive terminal"),
                "{error}"
            );
        }
    }
    let result = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .env("PROGRAMDATA", dest.path().join("programdata"))
        .args(["cleanup", "--candidates"])
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(result.stdout.is_empty());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("permission denied")
            && error.contains(denied_path.file_name().unwrap().to_str().unwrap()),
        "{error}"
    );
}

#[cfg(unix)]
#[test]
fn listing_and_search_denials_stop_foreground_outputs() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = DisposableTree::new().unwrap();
    let root = fixture.root();
    let blocked = root.join("blocked directory");
    fs::create_dir(&blocked).unwrap();
    for (mode, search_check) in [(0o100, false), (0o400, true)] {
        fs::set_permissions(&blocked, fs::Permissions::from_mode(mode)).unwrap();
        let result = if search_check {
            fs::metadata(blocked.join(".")).map(|_| ())
        } else {
            fs::read_dir(&blocked).map(|_| ())
        };
        let kind = result.map_err(|error| error.kind());
        let checks = std::panic::catch_unwind(|| match kind {
            Ok(()) => eprintln!("process bypasses the test directory's access restrictions"),
            Err(kind) => {
                assert_eq!(kind, std::io::ErrorKind::PermissionDenied);
                assert_foreground_denied(&root, &blocked);
                assert_foreground_denied(&blocked, &blocked);
            }
        });
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        if let Err(panic) = checks {
            std::panic::resume_unwind(panic);
        }
    }
}

#[cfg(windows)]
#[test]
fn acl_listing_and_metadata_denials_stop_foreground_outputs() {
    use std::{io::Write, os::windows::fs::OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

    // An elevated administrator normally has this privilege disabled in the
    // process token; the scanner enables it only on a temporary thread token.
    let backup_available = windows_security::process_has_backup_privilege().unwrap();

    let temp = tempfile::tempdir().unwrap();
    let blocked = temp.path().join("blocked directory");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("listed file"), "payload").unwrap();
    with_deny_acl(&blocked, "RD", || {
        let path = fs::canonicalize(&blocked).unwrap();
        match fs::read_dir(&path).and_then(|mut entries| entries.next().transpose()) {
            Ok(_) => writeln!(
                std::io::stderr(),
                "ACL capability: the effective token could still enumerate after the deny ACL"
            )
            .unwrap(),
            Err(denied) => {
                assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
                if backup_available {
                    assert_success(
                        &render(temp.path())
                            .env("PROGRAMDATA", temp.path().join("programdata"))
                            .output()
                            .unwrap(),
                    );
                } else {
                    assert_foreground_denied(temp.path(), &blocked);
                    assert_foreground_denied(&blocked, &blocked);
                }
                writeln!(
                    std::io::stderr(),
                    "ACL capability: verified native listing denial"
                )
                .unwrap();
            }
        }
    });

    let no_metadata = temp.path().join("blocked metadata");
    fs::write(&no_metadata, "payload").unwrap();
    with_deny_acl(&no_metadata, "RA", || {
        let result = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .open(&no_metadata);
        match result {
            Ok(_) => writeln!(
                std::io::stderr(),
                "ACL capability: the filesystem still granted FILE_READ_ATTRIBUTES"
            )
            .unwrap(),
            Err(denied) => {
                assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
                if backup_available {
                    assert_success(
                        &render(temp.path())
                            .env("PROGRAMDATA", temp.path().join("programdata"))
                            .output()
                            .unwrap(),
                    );
                } else {
                    assert_foreground_denied(temp.path(), &no_metadata);
                }
            }
        }
    });
}

#[cfg(windows)]
fn with_deny_acl(path: &Path, right: &str, check: impl FnOnce() + std::panic::UnwindSafe) {
    use std::io::Write;

    use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES};
    let access = match right {
        "RD" => FILE_LIST_DIRECTORY,
        "RA" => FILE_READ_ATTRIBUTES,
        _ => panic!("unsupported fixture right: {right}"),
    };
    let mut acl = match windows_security::DenyAcl::apply(path, access) {
        Ok(acl) => acl,
        Err(error) => {
            writeln!(
                std::io::stderr(),
                "ACL capability: fixture could not set the {right} deny ACL: {error}"
            )
            .unwrap();
            return;
        }
    };
    let result = std::panic::catch_unwind(check);
    acl.restore().unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn explicit_local_index_uses_existing_data_until_refresh_is_requested() {
    use std::ops::ControlFlow;
    use zdirstat::index::Index;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"old").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let db = temp.path().join("selected.txt");
    let index = Index::open(&db).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[update]).unwrap();
    fs::write(root.join("file"), b"new content").unwrap();
    let run = |refresh| {
        let mut command = zdirstat();
        command
            .args(["--indexed", "--index-file"])
            .arg(&db)
            .arg("--metric")
            .arg("apparent")
            .arg(&root);
        if refresh {
            command.arg("--refresh-index");
        }
        command.output().unwrap()
    };
    let old = run(false);
    assert_success(&old);
    assert!(String::from_utf8_lossy(&old.stdout).contains("Apparent: 3 B"));
    let image = temp.path().join("indexed.png");
    let png_output = zdirstat()
        .args(["--indexed", "--index-file"])
        .arg(&db)
        .args([
            "--metric",
            "apparent",
            "--width",
            "480",
            "--height",
            "240",
            "--output-file",
        ])
        .arg(&image)
        .arg(&root)
        .output()
        .unwrap();
    assert_success(&png_output);
    let mut reader = png::Decoder::new(BufReader::new(fs::File::open(&image).unwrap()))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut pixels).unwrap();
    assert_eq!((reader.info().width, reader.info().height), (480, 240));
    let total = reader
        .info()
        .utf8_text
        .iter()
        .find(|text| text.keyword == "Total")
        .unwrap()
        .get_text()
        .unwrap();
    assert_eq!(total, "Apparent bytes / 3 B");
    let overwrite = zdirstat()
        .args(["--indexed", "--index-file"])
        .arg(&db)
        .arg("--output-file")
        .arg(&db)
        .arg(&root)
        .output()
        .unwrap();
    assert!(!overwrite.status.success());
    assert!(
        String::from_utf8_lossy(&overwrite.stderr)
            .contains("output path refers to the index database")
    );
    assert_success(&run(false));
    let refreshed = run(true);
    assert!(refreshed.status.success(), "{refreshed:?}");
    assert!(String::from_utf8_lossy(&refreshed.stdout).contains("Apparent: 11 B"));
}

#[cfg(target_os = "linux")]
#[test]
fn local_indexed_mft_uses_matching_database_or_reports_unavailable_without_walking() {
    use std::ops::ControlFlow;
    use zdirstat::index::Index;

    // The test redirects the user-scope database and needs a non-NTFS root.
    // SAFETY: geteuid has no arguments or side effects.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let filesystem = Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(temp.path())
        .output()
        .unwrap();
    let filesystem = String::from_utf8_lossy(&filesystem.stdout).to_lowercase();
    if filesystem.contains("fuse") || filesystem.contains("ntfs") {
        return;
    }
    let root = temp.path().join("root");
    let other = temp.path().join("other");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(root.join("file"), b"old").unwrap();
    let database = state.join("zdirstat/zdirstat/index.sqlite3");
    let run = |scope: &Path, explicit: Option<&Path>| {
        let mut command = zdirstat();
        command
            .args(["--indexed", "--scan-method", "mft", "--metric", "apparent"])
            .arg(scope)
            .env("HOME", &home)
            .env("XDG_STATE_HOME", &state)
            .current_dir(temp.path());
        if let Some(path) = explicit {
            command.arg("--index-file").arg(path);
        }
        command.output().unwrap()
    };

    let unavailable = run(&root, None);
    assert!(!unavailable.status.success());
    let error = String::from_utf8_lossy(&unavailable.stderr);
    assert!(
        error.contains("cannot read local MFT") && error.contains("--server"),
        "{error}"
    );
    assert!(!database.exists());

    let explicit = run(&root, Some(&temp.path().join("missing.sqlite3")));
    assert!(!explicit.status.success());
    let error = String::from_utf8_lossy(&explicit.stderr);
    assert!(
        error.contains("cannot read local index") && !error.contains("cannot read local MFT"),
        "{error}"
    );

    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let index = Index::open(&database).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let revision = index.commit(&[update]).unwrap().unwrap().revision;
    fs::write(root.join("file"), b"new contents").unwrap();
    let existing = run(&root, None);
    assert_success(&existing);
    assert!(String::from_utf8_lossy(&existing.stdout).contains("Apparent: 3 B"));

    let unmatched = run(&other, None);
    assert!(!unmatched.status.success());
    assert!(String::from_utf8_lossy(&unmatched.stderr).contains("cannot read local MFT"));
    assert_eq!(index.read().unwrap().watermark(), revision);
}

#[test]
fn read_only_requires_interactive_mode() {
    let output = zdirstat().arg("--read-only").output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--tui"), "{error}");
}

#[test]
fn selected_index_file_without_indexed_creates_and_scans_locally() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"contents").unwrap();
    let database = temp.path().join("chosen.sqlite3");
    let output = zdirstat()
        .args(["--index-file"])
        .arg(&database)
        .args(["--metric", "apparent"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(database.is_file());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Apparent: 8 B"));
}

#[test]
fn relative_index_file_is_created_in_the_launch_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let output = zdirstat()
        .current_dir(temp.path())
        .args([
            "--index-file",
            "relative.sqlite3",
            "--metric",
            "apparent",
            "root",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(temp.path().join("relative.sqlite3").is_file());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Apparent: 4 B"));
}

#[test]
fn test_port_precedence_and_validation() {
    use std::ffi::OsString;
    use zdirstat::util::env::{DEFAULT_TEST_PORT, Environment, TEST_PORT_ENV};

    let temp = tempfile::tempdir().unwrap();
    let empty = Environment::from_process([])
        .with_dotenv_dir(temp.path())
        .unwrap();
    assert_eq!(empty.test_port().unwrap(), DEFAULT_TEST_PORT);

    fs::write(temp.path().join(".env"), format!("{TEST_PORT_ENV}=19001\n")).unwrap();
    let from_env = Environment::from_process([])
        .with_dotenv_dir(temp.path())
        .unwrap();
    assert_eq!(from_env.test_port().unwrap(), 19001);

    fs::write(
        temp.path().join(".env.local"),
        format!("{TEST_PORT_ENV}=19002\n"),
    )
    .unwrap();
    let from_local = Environment::from_process([])
        .with_dotenv_dir(temp.path())
        .unwrap();
    assert_eq!(from_local.test_port().unwrap(), 19002);

    let process =
        Environment::from_process([(OsString::from(TEST_PORT_ENV), OsString::from("19003"))])
            .with_dotenv_dir(temp.path())
            .unwrap();
    assert_eq!(process.test_port().unwrap(), 19003);

    let bad_process =
        Environment::from_process([(OsString::from(TEST_PORT_ENV), OsString::from("0"))])
            .with_dotenv_dir(temp.path())
            .unwrap();
    let err = bad_process.test_port().unwrap_err();
    assert!(err.contains("process environment"), "{err}");

    fs::write(
        temp.path().join(".env.local"),
        format!("{TEST_PORT_ENV}=not-a-port\n"),
    )
    .unwrap();
    let bad_local = Environment::from_process([])
        .with_dotenv_dir(temp.path())
        .unwrap();
    let err = bad_local.test_port().unwrap_err();
    assert!(err.contains(".env.local"), "{err}");
}
