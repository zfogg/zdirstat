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
