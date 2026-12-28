use std::process::Command;

#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/test_port.rs"]
mod test_port;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/windows_security.rs"]
mod windows_security;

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
        text.contains("--root")
            && text.contains("--start")
            && text.contains("--port")
            && text.contains("default: true")
            && text.contains("--name"),
        "{text}"
    );
    #[cfg(windows)]
    assert!(text.contains("--system-install-dir"), "{text}");
}

#[test]
fn service_install_rejects_invalid_port_before_installation() {
    for port in ["0", "65536", "not-a-port"] {
        let output = run(&[
            "service",
            "install",
            "--user",
            "--port",
            port,
            "--start=false",
        ]);
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("State installed"));
    }
}

#[test]
fn service_names_are_validated_before_lifecycle_operations() {
    for verb in ["install", "start", "stop", "restart", "uninstall"] {
        let output = run(&["service", verb, "--user", "--name", "Invalid/Name"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("service name must"));
    }
}

#[cfg(windows)]
#[test]
fn user_install_rejects_system_install_directory_before_writing() {
    let temporary = tempfile::tempdir().unwrap();
    let destination = temporary.path().join("not-created");
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args([
            "service",
            "install",
            "--user",
            "--start=false",
            "--system-install-dir",
        ])
        .arg(&destination)
        .env("TEMP", temporary.path())
        .env("TMP", temporary.path())
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("applies only to system scope"));
    assert!(!destination.exists());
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
fn unsearchable_user_root_is_rejected_before_installation() {
    use std::{fs, os::unix::fs::PermissionsExt};

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("unsearchable");
    let config = temporary.path().join("config");
    let state = temporary.path().join("state");
    fs::create_dir(&root).unwrap();
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let _restore = Restore(root.clone());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(fs::read_dir(&root).unwrap().next().is_none());
    assert_eq!(
        fs::metadata(root.join(".")).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "install", "--user", "--start=false", "--root"])
        .arg(&root)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_STATE_HOME", &state)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("traverse scan root") && error.contains("permission denied"),
        "{error}"
    );
    assert!(
        !config.exists(),
        "installer wrote configuration for an unsearchable root"
    );
    assert!(
        !state.join("zdirstat/zdirstat").exists(),
        "installer created service state for an unsearchable root"
    );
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
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("permission denied") && error.contains("sudo"),
        "{error}"
    );
    assert!(
        !config.exists(),
        "installer wrote configuration for an unreadable root"
    );
    assert!(
        !state.join("zdirstat/zdirstat").exists(),
        "installer created service state for an unreadable root"
    );
}

#[cfg(windows)]
#[test]
fn unreadable_user_root_is_rejected_before_installation() {
    use std::fs;
    use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("restricted");
    let config = temporary.path().join("appdata");
    let state = temporary.path().join("local");
    fs::create_dir(&root).unwrap();
    let acl = windows_security::DenyAcl::apply(&root, FILE_LIST_DIRECTORY).unwrap();
    if fs::read_dir(&root).is_ok() {
        eprintln!("process can bypass fixture ACL; skipping access check");
        return;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "install", "--user", "--start=false", "--root"])
        .arg(&root)
        .env("PROGRAMDATA", temporary.path().join("programdata"))
        .env("APPDATA", &config)
        .env("LOCALAPPDATA", &state)
        .env("USERPROFILE", temporary.path())
        .env("HOME", temporary.path())
        .env("TEMP", temporary.path())
        .env("TMP", temporary.path())
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    drop(acl);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{error}");
    assert!(
        error.contains("permission denied")
            && error.contains("Windows+X")
            && error.contains("then A"),
        "{error}"
    );
    assert!(
        !config.exists(),
        "installer wrote configuration for an unreadable root"
    );
    assert!(
        !state.exists(),
        "installer created service state for an unreadable root"
    );
}

#[cfg(any(unix, windows))]
fn assert_foreground_root_denied(temp: &std::path::Path, root: &std::path::Path) {
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };
    for server in [false, true] {
        let state = temp.join(if server {
            "server-state"
        } else {
            "index-state"
        });
        let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
        if server {
            command.args(["server", "--index", "--port", "0"]);
        } else {
            command.arg("index");
        }
        let mut child = command
            .arg("--root")
            .arg(root)
            .arg("--data-dir")
            .arg(&state)
            .env("PROGRAMDATA", temp.join("programdata"))
            .env("APPDATA", temp.join("appdata"))
            .env("USERPROFILE", temp)
            .env("HOME", temp)
            .env("XDG_CONFIG_HOME", temp.join("config"))
            .env("XDG_STATE_HOME", temp.join("state"))
            .env("LOCALAPPDATA", temp.join("local"))
            .env("TEMP", temp)
            .env("TMP", temp)
            .env("OTEL_SDK_DISABLED", "true")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let _ = child.wait();
                panic!("indexer did not reject unreadable root promptly");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{error}");
        assert!(error.contains("permission denied"), "{error}");
        #[cfg(windows)]
        assert!(
            error.contains("Administrator terminal")
                && error.contains("Windows+X")
                && error.contains("then A"),
            "{error}"
        );
        #[cfg(unix)]
        assert!(error.contains("sudo"), "{error}");
        assert!(!state.exists(), "unreadable root created index state");
    }
}

#[cfg(windows)]
#[test]
fn foreground_indexers_reject_unreadable_root_before_creating_state() {
    use std::fs;
    use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("restricted");
    fs::create_dir(&root).unwrap();
    let acl = windows_security::DenyAcl::apply(&root, FILE_LIST_DIRECTORY).unwrap();
    if fs::read_dir(&root).is_ok() {
        eprintln!("process can bypass fixture ACL; skipping access check");
        drop(acl);
        return;
    }
    assert_foreground_root_denied(temp.path(), &root);
    drop(acl);
}

#[cfg(unix)]
#[test]
fn foreground_indexers_reject_unreadable_root_before_creating_state() {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};
    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("restricted");
    fs::create_dir(&root).unwrap();
    let _restore = Restore(root.clone());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
    assert_foreground_root_denied(temp.path(), &root);
}

#[cfg(target_os = "linux")]
#[test]
fn reinstall_from_installed_executable_attempts_start() {
    use std::{fs, os::unix::fs::PermissionsExt};
    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let commands = temp.path().join("commands");
    let data = temp.path().join("data");
    let binary = data.join("zdirstat/zdirstat/bin/zdirstat");
    let calls = temp.path().join("calls");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&commands).unwrap();
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_zdirstat"), &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let systemctl = commands.join("systemctl");
    fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$ZDIRSTAT_TEST_CALLS\"\n[ \"$2\" != start ]\n",
    )
    .unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(commands).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new(&binary)
        .args(["service", "install", "--user", "--root"])
        .arg(&root)
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_DATA_HOME", data)
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("ZDIRSTAT_TEST_CALLS", &calls)
        .env("PATH", path)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success()); // The fake systemctl rejects start deliberately.
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("service installed, but start failed")
    );
    assert!(
        fs::read_to_string(calls)
            .unwrap()
            .lines()
            .any(|line| line == "--user start zdirstat.service")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn user_install_without_start_registers_and_preserves_existing_config() {
    use std::{
        fs,
        os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    };

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    let commands = temporary.path().join("commands");
    let calls = temporary.path().join("systemctl-calls");
    let config_home = temporary.path().join("config");
    let data_home = temporary.path().join("data");
    let state_home = temporary.path().join("state");
    let binary = temporary
        .path()
        .join(std::ffi::OsString::from_vec(b"zdirstat-\xff".to_vec()));
    let temp_home = temporary
        .path()
        .join(std::ffi::OsString::from_vec(b"tmp-\xfe".to_vec()));
    fs::create_dir(&root).unwrap();
    fs::create_dir(&commands).unwrap();
    fs::create_dir(&temp_home).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_zdirstat"), &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let systemctl = commands.join("systemctl");
    fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$ZDIRSTAT_TEST_CALLS\"\nif [ \"$2\" = stop ] && [ \"${ZDIRSTAT_TEST_FAIL_STOP:-}\" = 1 ]; then exit 1; fi\n",
    )
    .unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(commands).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let install = |selected_root: &std::path::Path, fail_stop: bool, port: Option<&str>| {
        let mut command = Command::new(&binary);
        command
            .args(["service", "install", "--user", "--start=false", "--root"])
            .arg(selected_root);
        if let Some(port) = port {
            command.args(["--port", port]);
        }
        command
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_STATE_HOME", &state_home)
            .env("TMPDIR", &temp_home)
            .env("ZDIRSTAT_TEST_CALLS", &calls)
            .env("ZDIRSTAT_TEST_FAIL_STOP", if fail_stop { "1" } else { "0" })
            .env("PATH", &path)
            .env("OTEL_SDK_DISABLED", "true")
            .output()
            .unwrap()
    };
    let first = install(&root, false, Some("28119"));
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let config = config_home.join("zdirstat/zdirstat/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    assert!(original.contains("28119"), "{original}");
    let custom = format!("{original}\n# User settings survive reinstall.\n");
    fs::write(&config, &custom).unwrap();
    let second = install(&root, false, None);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), custom);
    let wrong_port = install(&root, false, Some("28120"));
    assert!(!wrong_port.status.success());
    assert!(String::from_utf8_lossy(&wrong_port.stderr).contains("API port differs"));
    assert_eq!(fs::read_to_string(&config).unwrap(), custom);
    assert!(data_home.join("zdirstat/zdirstat/bin/zdirstat").is_file());
    assert!(config_home.join("systemd/user/zdirstat.service").is_file());
    let other_root = temporary.path().join("other-root");
    fs::create_dir(&other_root).unwrap();
    let rejected = install(&other_root, false, None);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("roots differ"));
    let executable = data_home.join("zdirstat/zdirstat/bin/zdirstat");
    fs::write(&executable, b"old executable").unwrap();
    let failed_stop = install(&root, true, None);
    assert!(!failed_stop.status.success());
    assert_eq!(fs::read(executable).unwrap(), b"old executable");
    let calls = fs::read_to_string(calls).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "--user daemon-reload",
            "--user enable zdirstat.service",
            "--user stop zdirstat.service",
            "--user daemon-reload",
            "--user enable zdirstat.service",
            "--user stop zdirstat.service",
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn user_install_ignores_relative_xdg_paths() {
    use std::{fs, os::unix::fs::PermissionsExt};

    if zdirstat::util::elevation::is_elevated().unwrap() {
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    let commands = temporary.path().join("commands");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&commands).unwrap();
    let systemctl = commands.join("systemctl");
    fs::write(&systemctl, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(commands).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "install", "--user", "--start=false", "--root"])
        .arg(&root)
        .env("HOME", temporary.path())
        .env("XDG_CONFIG_HOME", "relative-config")
        .env("XDG_DATA_HOME", "relative-data")
        .env("XDG_STATE_HOME", "relative-state")
        .env("PATH", path)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        temporary
            .path()
            .join(".config/zdirstat/zdirstat/config.toml")
            .is_file()
    );
    assert!(
        temporary
            .path()
            .join(".config/systemd/user/zdirstat.service")
            .is_file()
    );
    assert!(
        temporary
            .path()
            .join(".local/share/zdirstat/zdirstat/bin/zdirstat")
            .is_file()
    );
    assert!(
        temporary
            .path()
            .join(".local/state/zdirstat/zdirstat")
            .is_dir()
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
fn index_migration_preserves_source_and_refuses_busy_or_existing_destinations() {
    use std::{fs, ops::ControlFlow};
    use zdirstat::{api::WriterLease, index::Index};

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    let source = temporary.path().join("old-state");
    let target = temporary.path().join("new-state");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(root.join("kept"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let source_db = source.join("index.sqlite3");
    let index = Index::open(&source_db).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    drop(index);
    // Keep a committed change in WAL so the copied database must include it.
    let wal = rusqlite::Connection::open(&source_db).unwrap();
    wal.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE migration_marker (value TEXT); INSERT INTO migration_marker VALUES ('from-wal');").unwrap();
    let migrate = |config: Option<&std::path::Path>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
        command
            .args(["service", "__migrate-index", "--source-data"])
            .arg(&source)
            .arg("--target-data")
            .arg(&target)
            .env("OTEL_SDK_DISABLED", "true");
        if let Some(config) = config {
            command.arg("--source-config").arg(config);
        }
        command.output().unwrap()
    };
    let (lease, _) = WriterLease::acquire_for_index(&source, &source_db).unwrap();
    assert!(!migrate(None).status.success());
    assert!(!target.join("index.sqlite3").exists());
    drop(lease);
    let custom = temporary.path().join("custom.toml");
    fs::write(&custom, "[daemon]\nindex_file = 'custom.sqlite'\n").unwrap();
    assert!(!migrate(Some(&custom)).status.success());
    assert!(!target.join("index.sqlite3").exists());
    let output = migrate(None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stderr.contains(&0x1b),
        "redirected output contains terminal controls"
    );
    for database in [&source_db, &target.join("index.sqlite3")] {
        let index = Index::open_existing(database).unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("kept"))
                .unwrap()
                .is_some()
        );
        let connection = rusqlite::Connection::open(database).unwrap();
        let marker: String = connection
            .query_row("SELECT value FROM migration_marker", [], |row| row.get(0))
            .unwrap();
        assert_eq!(marker, "from-wal");
    }
    assert!(!migrate(None).status.success());
    assert!(source_db.exists());

    let invalid_source = temporary.path().join("invalid-state");
    let unused_target = temporary.path().join("unused-state");
    fs::create_dir(&invalid_source).unwrap();
    fs::create_dir(&unused_target).unwrap();
    fs::write(invalid_source.join("index.sqlite3"), b"not a database").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["service", "__migrate-index", "--source-data"])
        .arg(&invalid_source)
        .arg("--target-data")
        .arg(&unused_target)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!unused_target.join("index.sqlite3").exists());
    assert!(fs::read_dir(&unused_target).unwrap().all(|item| {
        !item
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".index-migration-")
    }));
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
        .env("PROGRAMDATA", temp.path().join("programdata"))
        .env("APPDATA", temp.path().join("appdata"))
        .env("ZDIRSTAT_ENDPOINT", test_port::endpoint())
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
