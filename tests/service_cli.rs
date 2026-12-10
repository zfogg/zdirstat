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

#[cfg(windows)]
#[test]
fn cli_and_tui_create_pid_named_logs_in_local_app_data() {
    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["--tui"][..]] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
            .args(args)
            .env("LOCALAPPDATA", temp.path())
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
                .join("logs")
                .join(format!("{pid}.log"))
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
