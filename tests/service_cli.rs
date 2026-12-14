use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(args)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap()
}

#[test]
fn service_help_lists_lifecycle_and_install_defaults() {
    let output = run(&["service", "--help"]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    for verb in ["install", "start", "stop", "restart", "uninstall"] {
        assert!(text.contains(verb), "{text}");
    }
    let output = run(&["service", "install", "--help"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("--root") && text.contains("--start") && text.contains("default: true"),
        "{text}"
    );
}

#[test]
fn scopes_are_mutually_exclusive_and_bad_roots_fail_before_install() {
    let output = run(&[
        "service",
        "install",
        "--user=true",
        "--system=true",
        "--start=false",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    let missing = tempfile::tempdir().unwrap().path().join("does-not-exist");
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "install", "--user", "--start=false", "--root"])
        .arg(missing)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("State installed"));
}

#[test]
fn system_install_requires_elevation_before_installing() {
    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "install", "--system", "--start=false"])
        .env("TEMP", temporary.path())
        .env("TMP", temporary.path())
        .env("XDG_STATE_HOME", temporary.path())
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("require elevation"), "{error}");
    if cfg!(windows) {
        assert!(
            error.contains("Windows+X") && error.contains("then A"),
            "{error}"
        );
    } else {
        assert!(error.contains("sudo"), "{error}");
    }
    assert!(!String::from_utf8_lossy(&output.stdout).contains("State installed"));
}

#[cfg(unix)]
#[test]
fn unreadable_user_root_is_rejected_before_installation() {
    use std::{fs, os::unix::fs::PermissionsExt};

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("restricted");
    let config = temporary.path().join("config");
    let state = temporary.path().join("state");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "install", "--user", "--start=false", "--root"])
        .arg(&root)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_STATE_HOME", &state)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot read service root"));
    assert!(
        !config.exists(),
        "installer wrote configuration for an unreadable root"
    );
    assert!(
        !state.join("zdirstat/zdirstat").exists(),
        "installer created service state for an unreadable root"
    );
}

#[test]
fn standalone_server_and_indexer_expose_root_and_database_options() {
    let server = run(&["server", "--help"]);
    assert!(server.status.success());
    let server = String::from_utf8_lossy(&server.stdout);
    for flag in ["--index", "--root", "--index-file", "--scan-method"] {
        assert!(server.contains(flag), "{server}");
    }
    let indexer = run(&["index", "--help"]);
    assert!(indexer.status.success());
    let indexer = String::from_utf8_lossy(&indexer.stdout);
    for flag in ["--root", "--index-file", "--scan-method"] {
        assert!(indexer.contains(flag), "{indexer}");
    }
}

#[test]
fn argument_errors_are_logged_without_argument_values() {
    let temp = tempfile::tempdir().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .arg("--unrecognized-option=private-sentinel")
        .env("TMP", temp.path())
        .env("TEMP", temp.path())
        .env("XDG_STATE_HOME", temp.path())
        .env("OTEL_SDK_DISABLED", "true")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(!child.wait_with_output().unwrap().status.success());
    let directory = if cfg!(windows) {
        temp.path().join("zdirstat")
    } else {
        temp.path().join("zdirstat/logs")
    };
    let log = std::fs::read_to_string(directory.join(format!("cli.{pid}.log"))).unwrap();
    assert!(log.contains("argument error: UnknownArgument"), "{log}");
    assert!(!log.contains("private-sentinel"));
}

#[cfg(unix)]
#[test]
fn relative_xdg_state_directory_falls_back_to_home() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .arg("--help")
        .current_dir(&work)
        .env("HOME", temp.path())
        .env("XDG_STATE_HOME", "relative-state")
        .env("OTEL_SDK_DISABLED", "true")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(child.wait_with_output().unwrap().status.success());
    assert!(
        temp.path()
            .join(".local/state/zdirstat/logs")
            .join(format!("cli.{pid}.log"))
            .is_file()
    );
    assert!(!work.join("relative-state").exists());
}

#[cfg(windows)]
#[test]
fn cli_and_tui_create_pid_named_logs_in_user_temp() {
    let temp = tempfile::tempdir().unwrap();
    for (args, mode) in [(&["--help"][..], "cli"), (&["--tui"][..], "tui")] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
            .args(args)
            .env("TMP", temp.path())
            .env("TEMP", temp.path())
            .env("OTEL_SDK_DISABLED", "true")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(
            temp.path()
                .join("zdirstat")
                .join(format!("{mode}.{pid}.log"))
                .is_file()
        );
    }
}

#[cfg(windows)]
#[test]
fn unelevated_local_index_defaults_to_user_service_state() {
    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .arg("--indexed")
        .current_dir(temp.path())
        .env("LOCALAPPDATA", temp.path())
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("service") && error.contains("user") && error.contains("index.sqlite3"),
        "{error}"
    );
}
