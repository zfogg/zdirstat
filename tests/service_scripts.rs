use std::{fs, process::Command};

#[cfg(unix)]
#[test]
fn system_lease_check_runs_as_the_state_owner() {
    let script = include_str!("../scripts/service.sh");
    let start = script.find("prepare_lease_control() {").unwrap();
    let end = script[start..].find("wait_stopped() {").unwrap() + start;
    let check = format!(
        r#"
set -eu
die() {{ echo "$*" >&2; exit 1; }}
stat() {{ printf '%s\n' "$fake_owner"; }}
sudo() {{ printf '%s\n' "$*"; }}
control_fixture() {{ printf 'direct %s\n' "$*"; }}
{}
control=control_fixture; data='/test/state with spaces'; backend=systemd
scope=system; fake_owner=12345
prepare_lease_control
[ "$(lease_stopped)" = '-n -u #12345 -- control_fixture daemon stopped --data-dir /test/state with spaces' ]
scope=system; fake_owner=0
prepare_lease_control
[ "$(lease_stopped)" = 'direct daemon stopped --data-dir /test/state with spaces' ]
scope=user
prepare_lease_control
[ "$(lease_stopped)" = 'direct daemon stopped --data-dir /test/state with spaces' ]
"#,
        &script[start..end]
    );
    let output = Command::new("sh").args(["-c", &check]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn inaccessible_legacy_lock_is_reported_without_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("writer.lock");
    fs::write(&lock, b"existing lock").unwrap();
    let script = include_str!("../scripts/service.sh");
    let start = script.find("prepare_lease_control() {").unwrap();
    let end = script[start..].find("wait_stopped() {").unwrap() + start;
    let check = format!(
        r#"
set -eu
die() {{ echo "$*" >&2; exit 1; }}
stat() {{ printf '12345\n'; }}
sudo() {{ return 1; }}
{}
scope=system; backend=systemd; data=$ZDIRSTAT_TEST_STATE
prepare_lease_control
"#,
        &script[start..end]
    );
    let output = Command::new("sh")
        .args(["-c", &check])
        .env("ZDIRSTAT_TEST_STATE", temp.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot access"));
    assert_eq!(fs::read(lock).unwrap(), b"existing lock");
}

#[cfg(unix)]
#[test]
fn failed_lease_preflight_does_not_stop_system_service() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("stopped");
    let script = include_str!("../scripts/service.sh");
    let start = script.find("\nstop() {").unwrap();
    let end = script[start..].find("\ncase \"$action\" in").unwrap() + start;
    let check = format!(
        r#"
set -eu
select_control() {{ :; }}
prepare_lease_control() {{ exit 1; }}
systemctl_for_scope() {{ touch "$ZDIRSTAT_STOP_MARKER"; }}
wait_stopped() {{ :; }}
{}
backend=systemd; unit=fixture.service
if (stop); then exit 1; fi
[ ! -e "$ZDIRSTAT_STOP_MARKER" ]
"#,
        &script[start..end]
    );
    let output = Command::new("sh")
        .args(["-c", &check])
        .env("ZDIRSTAT_STOP_MARKER", marker)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn failed_reinstall_stop_does_not_change_state_owner() {
    let temp = tempfile::tempdir().unwrap();
    let definition = temp.path().join("existing.service");
    fs::write(&definition, b"existing").unwrap();
    let script = include_str!("../scripts/service.sh");
    let start = script.find("install_files() {").unwrap();
    let end = script[start..].find("require_install() {").unwrap() + start;
    let check = format!(
        r#"
set -eu
die() {{ echo "$*" >&2; exit 1; }}
absolute() {{ :; }}
mkdir() {{ :; }}
chown() {{ echo ownership-changed; }}
chmod() {{ echo mode-changed; }}
stop() {{ echo stop-attempted; return 1; }}
{}
binary=/bin/sh; source_config=; validate_config=; check_root=; check_method=; check_port=
scope=system; stage=; identity=fixture; group=fixture
program=/unused; config_dir=/unused; data=/unused; config=/unused/config
definition=$ZDIRSTAT_TEST_DEFINITION
install_files
"#,
        &script[start..end]
    );
    let output = Command::new("sh")
        .args(["-c", &check])
        .env("ZDIRSTAT_TEST_DEFINITION", definition)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("stop-attempted"));
    assert!(!stdout.contains("ownership-changed") && !stdout.contains("mode-changed"));
}

#[cfg(unix)]
#[test]
fn failed_reinstall_config_validation_does_not_stop_or_change_state_owner() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let definition = temp.path().join("existing.service");
    let existing_config = temp.path().join("existing.toml");
    let candidate_config = temp.path().join("candidate.toml");
    let rejecting_binary = temp.path().join("fake-zdirstat");
    fs::write(&definition, b"existing").unwrap();
    fs::write(&existing_config, b"[daemon]\nroots = ['/existing']\n").unwrap();
    fs::write(&candidate_config, b"[daemon]\nroots = ['/candidate']\n").unwrap();
    fs::write(&rejecting_binary, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&rejecting_binary, fs::Permissions::from_mode(0o755)).unwrap();
    let script = include_str!("../scripts/service.sh");
    let start = script.find("install_files() {").unwrap();
    let end = script[start..].find("require_install() {").unwrap() + start;
    for validate_config in ["1", ""] {
        let check = format!(
            r#"
set -eu
die() {{ echo "$*" >&2; exit 1; }}
absolute() {{ :; }}
mkdir() {{ :; }}
chown() {{ echo ownership-changed; }}
chmod() {{ echo mode-changed; }}
stop() {{ echo stop-attempted; }}
{}
binary=$ZDIRSTAT_TEST_BINARY
source_config=$ZDIRSTAT_TEST_CANDIDATE
validate_config=$ZDIRSTAT_TEST_VALIDATE
check_root=1; check_method=; check_port=
scope=system; stage=; identity=fixture; group=fixture
program=/unused; config_dir=/unused; data=/unused
config=$ZDIRSTAT_TEST_EXISTING
definition=$ZDIRSTAT_TEST_DEFINITION
install_files
"#,
            &script[start..end]
        );
        let output = Command::new("sh")
            .args(["-c", &check])
            .env("ZDIRSTAT_TEST_BINARY", &rejecting_binary)
            .env("ZDIRSTAT_TEST_EXISTING", &existing_config)
            .env("ZDIRSTAT_TEST_CANDIDATE", &candidate_config)
            .env("ZDIRSTAT_TEST_VALIDATE", validate_config)
            .env("ZDIRSTAT_TEST_DEFINITION", &definition)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("stop-attempted")
                && !stdout.contains("ownership-changed")
                && !stdout.contains("mode-changed"),
            "validate_config={validate_config:?} stdout={stdout}"
        );
    }
}

fn script() -> Command {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    if cfg!(windows) {
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-File"])
            .arg(root.join("service/windows/service.ps1"));
        command
    } else {
        let mut command = Command::new("sh");
        command.arg(root.join("scripts/service.sh"));
        command
    }
}

#[test]
fn help_and_invalid_scope_return_the_expected_status() {
    let (help, invalid) = if cfg!(windows) {
        ("-Help", "-Install=unknown")
    } else {
        ("--help", "--install=unknown")
    };
    let shown = script().arg(help).output().unwrap();
    assert!(shown.status.success());
    let usage = String::from_utf8_lossy(&shown.stdout);
    assert!(
        usage.contains("user") && usage.contains("system"),
        "{usage}"
    );
    let bad = script().arg(invalid).output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("Invalid service scope"));
}

#[cfg(unix)]
#[test]
fn unix_missing_binary_still_checks_the_lease_before_removal() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let result = Command::new("sh")
        .arg(root.join("tests/unix_missing_service_binary.sh"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(unix)]
#[test]
fn mac_user_install_checks_launchd_domain_before_copying() {
    use std::os::unix::fs::PermissionsExt;
    // The user-scope manager intentionally rejects root before domain checks.
    // SAFETY: geteuid only reads the process identity.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    for (name, body) in [
        ("uname", "#!/bin/sh\nprintf 'Darwin\\n'\n"),
        ("launchctl", "#!/bin/sh\nexit 1\n"),
    ] {
        let executable = fixture.path().join(name);
        fs::write(&executable, body).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut paths = vec![fixture.path().to_owned()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let output = script()
        .args([
            "--install=user",
            "--binary=/no-such-zdirstat-binary",
            "--name=zdirstat-headless-test",
        ])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("accessible gui/"), "{error}");
    assert!(!error.contains("Executable unavailable"), "{error}");
}

#[cfg(unix)]
#[test]
fn mac_user_install_accepts_headless_background_domain() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid only reads the process identity.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    for (name, body) in [
        ("uname", "#!/bin/sh\nprintf 'Darwin\\n'\n"),
        (
            "launchctl",
            "#!/bin/sh\ncase \"$*\" in 'print user/'*/*) exit 1 ;; 'print user/'*) exit 0 ;; *) exit 1 ;; esac\n",
        ),
    ] {
        let executable = fixture.path().join(name);
        fs::write(&executable, body).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut paths = vec![fixture.path().to_owned()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let output = script()
        .args([
            "--install=user",
            "--binary=/no-such-zdirstat-binary",
            "--name=zdirstat-headless-test",
        ])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("HOME", fixture.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Executable unavailable"), "{error}");
    assert!(!error.contains("accessible"), "{error}");
}

#[cfg(unix)]
#[test]
fn mac_user_install_uses_background_for_new_and_preserves_existing_gui() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid only reads the process identity.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for existing_gui in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("uname", "#!/bin/sh\nprintf 'Darwin\\n'\n"),
            ("plutil", "#!/bin/sh\nexit 0\n"),
            ("zdirstat-fixture", "#!/bin/sh\nexit 0\n"),
            (
                "launchctl",
                "#!/bin/sh\ncase \"$1:$2\" in print:gui/*/*|print:user/*/*) exit 1 ;; print:gui/*|print:user/*) exit 0 ;; disable:*) exit 0 ;; enable:*) printf '%s\\n' \"$2\" >> \"$LAUNCH_LOG\"; exit 0 ;; *) exit 1 ;; esac\n",
            ),
        ] {
            let executable = fixture.path().join(name);
            fs::write(&executable, body).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let definition = fixture
            .path()
            .join("Library/LaunchAgents/gg.zfo.zdirstat.zdirstat-fixture.plist");
        if existing_gui {
            fs::create_dir_all(definition.parent().unwrap()).unwrap();
            fs::write(&definition, "existing GUI agent").unwrap();
            let installed = fixture
                .path()
                .join("Library/Application Support/zdirstat/zdirstat-fixture/bin/zdirstat");
            fs::create_dir_all(installed.parent().unwrap()).unwrap();
            fs::write(&installed, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut paths = vec![fixture.path().to_owned()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let output = script()
            .args(["--install=user", "--name=zdirstat-fixture"])
            .arg(format!(
                "--binary={}",
                fixture.path().join("zdirstat-fixture").display()
            ))
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("HOME", fixture.path())
            .env("LAUNCH_LOG", fixture.path().join("launch.log"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let plist = fs::read_to_string(definition).unwrap();
        assert_eq!(
            plist.contains("<key>LimitLoadToSessionType</key><string>Background</string>"),
            !existing_gui
        );
        let domain = fs::read_to_string(fixture.path().join("launch.log")).unwrap();
        assert!(
            domain.starts_with(if existing_gui { "gui/" } else { "user/" }),
            "{domain}"
        );
        let output = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.contains(if existing_gui {
                "Domain gui/"
            } else {
                "Domain user/"
            }),
            "{output}"
        );
    }
}

#[cfg(unix)]
#[test]
fn mac_uninstall_handles_absent_gui_only_after_index_is_released() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid only reads the process identity.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for (stopped, domain_status, removed) in
        [(false, 125, false), (true, 125, true), (true, 1, false)]
    {
        let fixture = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("uname", "#!/bin/sh\nprintf 'Darwin\\n'\n"),
            (
                "launchctl",
                "#!/bin/sh\ncase \"$1:$2\" in print:gui/*/*|print:user/*/*) exit 1 ;; print:gui/*) exit \"$DOMAIN_STATUS\" ;; print:user/*) exit 0 ;; *) exit 1 ;; esac\n",
            ),
        ] {
            let executable = fixture.path().join(name);
            fs::write(&executable, body).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let definition = fixture
            .path()
            .join("Library/LaunchAgents/gg.zfo.zdirstat.zdirstat-fixture.plist");
        fs::create_dir_all(definition.parent().unwrap()).unwrap();
        fs::write(&definition, "existing GUI agent").unwrap();
        let executable = fixture
            .path()
            .join("Library/Application Support/zdirstat/zdirstat-fixture/bin/zdirstat");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(
            &executable,
            if stopped {
                "#!/bin/sh\nexit 0\n"
            } else {
                "#!/bin/sh\nexit 1\n"
            },
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let mut paths = vec![fixture.path().to_owned()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let output = script()
            .args(["--remove", "--scope=user", "--name=zdirstat-fixture"])
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("HOME", fixture.path())
            .env("DOMAIN_STATUS", domain_status.to_string())
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            removed,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(definition.exists(), !removed);
        if !stopped {
            assert!(String::from_utf8_lossy(&output.stderr).contains("has not released its index"));
        } else if !removed {
            assert!(String::from_utf8_lossy(&output.stderr).contains("Cannot inspect"));
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_compatibility_entry_point_forwards_arguments_and_exit_status() {
    let wrapper = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/service.ps1");
    let run = |argument| {
        Command::new("powershell.exe")
            .args(["-NoProfile", "-File"])
            .arg(&wrapper)
            .arg(argument)
            .output()
            .unwrap()
    };
    let help = run("-Help");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("LocalSystem"));
    let invalid = run("-Install=unknown");
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid service scope"));
}

#[cfg(windows)]
#[test]
fn windows_system_registration_update_is_fenced() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(root.join("tests/windows_service_registration.ps1"))
        .env(
            "ZDIRSTAT_WINDOWS_SCRIPT",
            root.join("service/windows/service.ps1"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_named_instances_use_distinct_program_directories() {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_WINDOWS_SCRIPT, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0) { throw 'Could not parse service script' }
$function = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Get-ProgramDirectory' }, $true)
if (!$function) { throw 'Program directory function missing' }
Invoke-Expression $function.Extent.Text
$base = 'C:\fixture\zdirstat'
$default = Get-ProgramDirectory $base 'zdirstat'
$first = Get-ProgramDirectory $base 'first'
$second = Get-ProgramDirectory $base 'second'
if ($default -ne 'C:\fixture\zdirstat\bin') { throw "Unexpected default path $default" }
if ($first -ne 'C:\fixture\zdirstat\instances\first\bin' -or $second -ne 'C:\fixture\zdirstat\instances\second\bin') { throw 'Named instance paths are not isolated' }
if ($default -eq $first -or $first -eq $second) { throw 'Instances share a binary directory' }
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", check])
        .env("ZDIRSTAT_WINDOWS_SCRIPT", script)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_config_selection_preserves_existing_service_settings() {
    let temporary = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_WINDOWS_SCRIPT, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0) { throw 'Could not parse service script' }
$function = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Find-ConfigRoot' }, $true)
if (!$function) { throw 'Config selection function missing' }
Invoke-Expression $function.Extent.Text
$app = Join-Path $env:ZDIRSTAT_FIXTURE 'app'
$config = Join-Path $env:ZDIRSTAT_FIXTURE 'config'
$legacy = Join-Path $env:ZDIRSTAT_FIXTURE 'legacy'
$candidates = @($app, $config, $legacy)
function Expect-Root($expected) {
    $actual = Find-ConfigRoot $candidates 'system' 'zdirstat'
    if ($actual -ne $expected) { throw "Expected $expected, got $actual" }
}
Expect-Root $app
New-Item -ItemType Directory -Path $legacy | Out-Null
Expect-Root $app
New-Item -ItemType Directory -Path $config | Out-Null
Expect-Root $app
$legacyService = Join-Path $legacy 'service\system\zdirstat'
New-Item -ItemType Directory -Path $legacyService -Force | Out-Null
Set-Content -LiteralPath (Join-Path $legacyService 'config.toml') -Value 'legacy'
Expect-Root $legacy
Set-Content -LiteralPath (Join-Path $config 'config.toml') -Value 'config'
Expect-Root $config
$appService = Join-Path $app 'service\system\zdirstat'
New-Item -ItemType Directory -Path $appService -Force | Out-Null
Set-Content -LiteralPath (Join-Path $appService 'config.toml') -Value 'app'
Expect-Root $app
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", check])
        .env("ZDIRSTAT_WINDOWS_SCRIPT", script)
        .env("ZDIRSTAT_FIXTURE", temporary.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_system_migration_prefers_registered_programdata_and_preserves_source() {
    use std::ops::ControlFlow;
    use zdirstat::index::Index;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let old = temp.path().join("programdata-state");
    let profile = temp.path().join("profile-state");
    let legacy = temp.path().join("legacy-state");
    let target = temp.path().join("new-state");
    for path in [&root, &old, &profile, &legacy, &target] {
        fs::create_dir(path).unwrap();
    }
    fs::create_dir(target.join("logs")).unwrap();
    fs::write(target.join("logs/existing.log"), b"keep log").unwrap();
    fs::write(root.join("from-programdata"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let old_index = Index::open(old.join("index.sqlite3")).unwrap();
    old_index
        .commit(&[old_index
            .scan(&root, |_| ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    drop(old_index);
    // A second candidate must not be chosen when the registered location exists.
    fs::write(profile.join("index.sqlite3"), b"not a valid index").unwrap();
    let other_root = temp.path().join("other-root");
    fs::create_dir(&other_root).unwrap();
    let profile_config = temp.path().join("profile-config.toml");
    let mismatched_config = temp.path().join("mismatched-config.toml");
    fs::write(
        &profile_config,
        format!(
            "[daemon]\nroots = [{}]\n",
            serde_json::to_string(&root.to_string_lossy()).unwrap()
        ),
    )
    .unwrap();
    fs::write(
        &mismatched_config,
        format!(
            "[daemon]\nroots = [{}]\n",
            serde_json::to_string(&other_root.to_string_lossy()).unwrap()
        ),
    )
    .unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_WINDOWS_SCRIPT, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0) { throw 'Could not parse service script' }
foreach ($name in @('Assert-RegularFile', 'Copy-SystemIndexIfNeeded')) {
    $definition = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (!$definition) { throw "Missing function $name" }
    Invoke-Expression $definition.Extent.Text
}
function Assert-AdminOnlyInstallPath([string] $Path, [bool] $IsFile = $false) { }
$options = @{}
$missingConfig = Join-Path $env:ZDIRSTAT_FIXTURE 'missing.toml'
Copy-SystemIndexIfNeeded $env:ZDIRSTAT_BINARY $env:ZDIRSTAT_TARGET $env:ZDIRSTAT_OLD $missingConfig $env:ZDIRSTAT_PROFILE $missingConfig $env:ZDIRSTAT_LEGACY $missingConfig
Copy-SystemIndexIfNeeded $env:ZDIRSTAT_BINARY $env:ZDIRSTAT_TARGET $env:ZDIRSTAT_OLD $missingConfig $env:ZDIRSTAT_PROFILE $missingConfig $env:ZDIRSTAT_LEGACY $missingConfig
$namedTarget = Join-Path $env:ZDIRSTAT_FIXTURE 'named-state'
New-Item -ItemType Directory -Path $namedTarget | Out-Null
$missingState = Join-Path $env:ZDIRSTAT_FIXTURE 'missing-state'
Copy-SystemIndexIfNeeded $env:ZDIRSTAT_BINARY $namedTarget $missingState $missingConfig '' $missingConfig $env:ZDIRSTAT_LEGACY $missingConfig
if (Test-Path -LiteralPath (Join-Path $namedTarget 'index.sqlite3')) { throw 'Named instance imported the default profile index' }
$profileTarget = Join-Path $env:ZDIRSTAT_FIXTURE 'profile-target'
New-Item -ItemType Directory -Path $profileTarget | Out-Null
Copy-Item -LiteralPath (Join-Path $env:ZDIRSTAT_OLD 'index.sqlite3') -Destination (Join-Path $env:ZDIRSTAT_PROFILE 'index.sqlite3') -Force
$mismatchTarget = Join-Path $env:ZDIRSTAT_FIXTURE 'mismatch-target'
New-Item -ItemType Directory -Path $mismatchTarget | Out-Null
$mismatchedConfig = Join-Path $env:ZDIRSTAT_FIXTURE 'mismatched-config.toml'
Copy-SystemIndexIfNeeded $env:ZDIRSTAT_BINARY $mismatchTarget $missingState $missingConfig $env:ZDIRSTAT_PROFILE $mismatchedConfig $env:ZDIRSTAT_LEGACY $missingConfig
if (Test-Path -LiteralPath (Join-Path $mismatchTarget 'index.sqlite3')) { throw 'Profile index with different roots was imported' }
$profileConfig = Join-Path $env:ZDIRSTAT_FIXTURE 'profile-config.toml'
Copy-SystemIndexIfNeeded $env:ZDIRSTAT_BINARY $profileTarget $missingState $missingConfig $env:ZDIRSTAT_PROFILE $profileConfig $env:ZDIRSTAT_LEGACY $missingConfig
if (!(Test-Path -LiteralPath (Join-Path $profileTarget 'index.sqlite3'))) { throw 'Default profile index was not migrated' }
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", check])
        .env("ZDIRSTAT_WINDOWS_SCRIPT", script)
        .env("ZDIRSTAT_BINARY", env!("CARGO_BIN_EXE_zdirstat"))
        .env("ZDIRSTAT_FIXTURE", temp.path())
        .env("ZDIRSTAT_TARGET", &target)
        .env("ZDIRSTAT_OLD", &old)
        .env("ZDIRSTAT_PROFILE", &profile)
        .env("ZDIRSTAT_LEGACY", &legacy)
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("not overwritten"));
    assert_eq!(
        fs::read(target.join("logs/existing.log")).unwrap(),
        b"keep log"
    );
    for database in [
        old.join("index.sqlite3"),
        target.join("index.sqlite3"),
        temp.path().join("profile-target/index.sqlite3"),
    ] {
        let index = Index::open_existing(database).unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("from-programdata"))
                .unwrap()
                .is_some()
        );
    }
}

#[cfg(windows)]
#[test]
fn embedded_windows_manager_is_self_contained() {
    let temp = tempfile::tempdir().unwrap();
    let embedded = temp.path().join("service.ps1");
    fs::write(
        &embedded,
        concat!(
            include_str!("../service/windows/permissions.ps1"),
            "\n",
            include_str!("../service/windows/service.ps1"),
        ),
    )
    .unwrap();
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-File"])
        .arg(embedded)
        .arg("-Help")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("LocalSystem"));
}

#[cfg(windows)]
#[test]
fn windows_install_reports_directory_creation_failure() {
    let temporary = tempfile::tempdir().unwrap();
    let binary = temporary.path().join("fixture.exe");
    fs::write(&binary, b"executable fixture").unwrap();
    let obstruction = temporary.path().join("not-a-directory");
    fs::write(&obstruction, b"preserve this file").unwrap();
    let result = script()
        .args(["-Install=user", "-Stage"])
        .arg(obstruction.join("stage"))
        .arg("-Binary")
        .arg(&binary)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "{error}");
    assert!(
        error.contains("Cannot install to") && error.contains("filesystem permissions"),
        "{error}"
    );
    assert_eq!(fs::read(&obstruction).unwrap(), b"preserve this file");
}

#[cfg(windows)]
#[test]
fn system_service_rejects_user_writable_executable_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let binary = temporary.path().join("fixture.exe");
    fs::write(&binary, b"executable fixture").unwrap();
    let stage = temporary.path().join("stage");
    let install_dir = temporary.path().join("unprotected-bin");
    let result = script()
        .args(["-Install=system", "-Stage"])
        .arg(&stage)
        .arg("-Binary")
        .arg(&binary)
        .arg("-InstallDir")
        .arg(&install_dir)
        .output()
        .unwrap();
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("administrator-protected directory"),
        "{error}"
    );
    assert!(!install_dir.join("zdirstat.exe").exists());
    assert!(!stage.join("service.json").exists());
}

#[cfg(windows)]
#[test]
fn windows_config_snapshot_detects_changes_after_validation() {
    let temporary = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SERVICE_SCRIPT, [ref] $tokens, [ref] $errors)
if ($errors.Count) { throw 'Could not parse service script' }
foreach ($name in @('Get-BinaryHash', 'Copy-VerifiedConfig', 'Assert-ConfigMatchesSnapshot')) {
    $function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (!$function) { throw "Missing function: $name" }
    . ([scriptblock]::Create($function.Extent.Text))
}
$config = Join-Path $env:ZDIRSTAT_TEST_ROOT 'config.toml'
[IO.File]::WriteAllText($config, 'validated')
$snapshot = Copy-VerifiedConfig $config $env:ZDIRSTAT_TEST_ROOT ''
Assert-ConfigMatchesSnapshot $config $snapshot
[IO.File]::WriteAllText($config, 'changed')
$failed = $false
try { Assert-ConfigMatchesSnapshot $config $snapshot } catch { $failed = $true }
if (!$failed -or [IO.File]::ReadAllText($snapshot) -ne 'validated') { throw 'Changed config was not rejected or snapshot changed' }
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", check])
        .env("ZDIRSTAT_SERVICE_SCRIPT", script)
        .env("ZDIRSTAT_TEST_ROOT", temporary.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_registered_legacy_state_moves_without_removing_original() {
    use std::ops::ControlFlow;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let old = temp.path().join("old");
    let target = temp.path().join("target");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&old).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let index = zdirstat::index::Index::open(old.join("index.sqlite3")).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    drop(index);
    let config = temp.path().join("old.toml");
    fs::write(
        &config,
        format!(
            "[daemon]\nroots = [{}]\n",
            serde_json::to_string(&root).unwrap()
        ),
    )
    .unwrap();
    let snapshot = temp.path().join("snapshot.toml");
    fs::copy(&config, &snapshot).unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SERVICE_SCRIPT, [ref] $tokens, [ref] $errors)
if ($errors.Count) { throw 'Could not parse service script' }
foreach ($name in @('Get-BinaryHash', 'Assert-ConfigMatchesSnapshot', 'Assert-RegularFile')) {
    $function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    . ([scriptblock]::Create($function.Extent.Text))
}
$block = $ast.Find({ param($node) $node -is [Management.Automation.Language.IfStatementAst] -and $node.Extent.Text -like '*__migrate-index*' -and $node.Extent.Text -like '*$relocateLegacyState*' }, $true)
if (!$block) { throw 'Legacy state migration block missing' }
function Ensure-Directory([string] $Path) { [void] [IO.Directory]::CreateDirectory($Path) }
function Ensure-AdminOnlyDirectory([string] $Path) { [void] [IO.Directory]::CreateDirectory($Path) }
$relocateLegacyState = $true; $registeredHash = ''
$config = $env:ZDIRSTAT_OLD_CONFIG; $existingConfigSnapshot = $env:ZDIRSTAT_SNAPSHOT
$requestedConfig = Join-Path $env:ZDIRSTAT_FIXTURE 'new/config.toml'
$data = $env:ZDIRSTAT_OLD_STATE; $requestedData = $env:ZDIRSTAT_TARGET
$requestedLogDirectory = Join-Path $requestedData 'logs'; $source = $env:ZDIRSTAT_BINARY
. ([scriptblock]::Create($block.Extent.Text))
if ($data -ne $requestedData -or $config -ne $requestedConfig -or !(Test-Path -LiteralPath (Join-Path $data 'index.sqlite3'))) { throw 'New registration paths or index missing' }
if (!(Test-Path -LiteralPath (Join-Path $env:ZDIRSTAT_OLD_STATE 'index.sqlite3'))) { throw 'Old index was removed' }
$data = $env:ZDIRSTAT_OLD_STATE; $config = $env:ZDIRSTAT_OLD_CONFIG
$failed = $false
try { . ([scriptblock]::Create($block.Extent.Text)) } catch { $failed = $true }
if (!$failed -or !(Test-Path -LiteralPath (Join-Path $data 'index.sqlite3'))) { throw 'Existing destination index was overwritten or old index removed' }
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", check])
        .env("ZDIRSTAT_SERVICE_SCRIPT", script)
        .env("ZDIRSTAT_FIXTURE", temp.path())
        .env("ZDIRSTAT_OLD_CONFIG", &config)
        .env("ZDIRSTAT_SNAPSHOT", snapshot)
        .env("ZDIRSTAT_OLD_STATE", &old)
        .env("ZDIRSTAT_TARGET", &target)
        .env("ZDIRSTAT_BINARY", env!("CARGO_BIN_EXE_zdirstat"))
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let migrated = zdirstat::index::Index::open_existing(target.join("index.sqlite3")).unwrap();
    assert!(
        migrated
            .read()
            .unwrap()
            .by_path(&root, &root.join("file"))
            .unwrap()
            .is_some()
    );
}

#[cfg(windows)]
#[test]
fn windows_legacy_service_path_matching_is_exact() {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SERVICE_SCRIPT, [ref] $tokens, [ref] $errors)
if ($errors.Count) { throw 'Could not parse service script' }
$function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Test-SameServicePath' }, $true)
. ([scriptblock]::Create($function.Extent.Text))
if (!(Test-SameServicePath 'C:\ProgramData\zdirstat\service\zdirstat\state' 'c:\programdata\zdirstat\service\zdirstat\state\')) { throw 'Equivalent paths did not match' }
if (!(Test-SameServicePath 'C:\ProgramData\zdirstat\service\state' 'c:\programdata\zdirstat\service\state\')) { throw 'Equivalent unnested paths did not match' }
if (Test-SameServicePath 'C:\ProgramData\zdirstat\service\other\state' 'C:\ProgramData\zdirstat\service\zdirstat\state') { throw 'Different instances matched' }
if (Test-SameServicePath 'C:\ProgramData\zdirstat\service\zdirstat\state-old' 'C:\ProgramData\zdirstat\service\zdirstat\state') { throw 'Prefix paths matched' }
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", check])
        .env("ZDIRSTAT_SERVICE_SCRIPT", script)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_system_control_fallback_uses_verified_copy() {
    let temporary = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SERVICE_SCRIPT, [ref] $tokens, [ref] $errors)
if ($errors.Count) { throw 'Could not parse service script' }
foreach ($name in @('Absolute-Path', 'Get-BinaryHash', 'Copy-VerifiedExecutable', 'Get-ControlExecutable')) {
    $function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (!$function) { throw "Missing function: $name" }
    . ([scriptblock]::Create($function.Extent.Text))
}
$script:checked = @()
function Assert-AdminOnlyInstallPath([string] $Path, [bool] $File = $false) {
    $script:checked += $Path
    if ($Path -eq $script:untrusted) { throw 'untrusted file' }
}
function New-AdminOnlyFile([string] $Path) {
    [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
}
$systemProfile = Join-Path $env:ZDIRSTAT_TEST_ROOT 'protected'
[IO.Directory]::CreateDirectory($systemProfile) | Out-Null
$fallback = Join-Path $env:ZDIRSTAT_TEST_ROOT 'fallback.exe'
[IO.File]::WriteAllText($fallback, 'control executable')
$untrusted = $fallback
$executable = Join-Path $env:ZDIRSTAT_TEST_ROOT 'missing.exe'
$scope = 'system'; $action = 'Remove'; $verifiedBinary = $null
$digest = [BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $fallback))).Replace('-', '')
$options = @{ ControlBinary = $fallback; BinaryDigest = $digest; BinaryBytes = (Get-Item $fallback).Length.ToString() }
$copy = Get-ControlExecutable
if ($copy -eq $fallback -or [IO.File]::ReadAllText($copy) -ne 'control executable' -or
    $checked -notcontains $systemProfile -or $checked -notcontains $copy) { throw 'Fallback was not verified in protected storage' }
if ((Get-ControlExecutable) -ne $copy) { throw 'Fallback copy was not reused' }
Remove-Item -LiteralPath $copy
$verifiedBinary = $null
$options.BinaryDigest = '0' * 64
$failed = $false
try { Get-ControlExecutable } catch { $failed = $true }
if (!$failed -or @(Get-ChildItem -LiteralPath $systemProfile).Count -ne 0) { throw 'Invalid fallback digest was accepted or left a file' }
$options = @{ ControlBinary = $fallback }
$failed = $false
try { Get-ControlExecutable } catch { $failed = $true }
if (!$failed) { throw 'Untrusted direct fallback was accepted' }
$scope = 'user'
if ((Get-ControlExecutable) -ne $fallback) { throw 'User fallback changed' }
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", check])
        .env("ZDIRSTAT_SERVICE_SCRIPT", script)
        .env("ZDIRSTAT_TEST_ROOT", temporary.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_protected_installer_creates_objects_with_explicit_security() {
    let temporary = tempfile::tempdir().unwrap();
    let permissions =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/permissions.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
. $env:ZDIRSTAT_PERMISSIONS_SCRIPT
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SERVICE_SCRIPT, [ref] $tokens, [ref] $errors)
if ($errors.Count) { throw 'Could not parse service script' }
foreach ($name in @('Get-BinaryHash', 'Copy-VerifiedConfig', 'Copy-VerifiedExecutable', 'Install-ExecutableAtomically', 'Replace-InstalledExecutable')) {
    $function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (!$function) { throw "Missing function: $name" }
    . ([scriptblock]::Create($function.Extent.Text))
}
foreach ($directory in @($true, $false)) {
    $acl = New-AdminOnlySecurity $directory
    Assert-AdminOnlyInstallAcl $acl 'fixture' $true
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544') { throw 'Wrong owner' }
}
# The test is unelevated: exercise the real creation methods with the current
# user standing in for Administrators, without relaxing production security.
function New-AdminOnlySecurity([bool] $Directory) {
    $acl = if ($Directory) { [Security.AccessControl.DirectorySecurity]::new() } else { [Security.AccessControl.FileSecurity]::new() }
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl.SetOwner($sid)
    $acl.SetAccessRuleProtection($true, $false)
    $inheritance = if ($Directory) { [Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit' } else { [Security.AccessControl.InheritanceFlags]::None }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, [Security.AccessControl.FileSystemRights]::FullControl, $inheritance, [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow))
    return $acl
}
function Assert-AdminOnlyInstallPath([string] $Path, [bool] $File = $false) {
    if ([IO.Path]::GetFileName($Path) -eq 'untrusted') { throw 'Untrusted fixture path' }
    if (!(Test-Path -LiteralPath $Path)) { throw 'Missing fixture path' }
}
$nested = Join-Path $env:ZDIRSTAT_TEST_ROOT 'nested\child'
Ensure-AdminOnlyDirectory $nested
if (!(Test-Path -LiteralPath $nested -PathType Container)) { throw 'Directory was not created' }
$destination = Join-Path $nested 'service.exe'
$file = New-AdminOnlyFile $destination
try { $file.WriteByte(42) } finally { $file.Dispose() }
$failed = $false
try { $file = New-AdminOnlyFile $destination; $file.Dispose() } catch { $failed = $true }
if (!$failed -or [IO.File]::ReadAllBytes($destination)[0] -ne 42) { throw 'Existing file was overwritten' }
$source = Join-Path $env:ZDIRSTAT_TEST_ROOT 'source'
[IO.File]::WriteAllText($source, 'verified data')
$digest = [BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $source))).Replace('-', '')
$binaryCopy = Copy-VerifiedExecutable $source $nested $digest (Get-Item $source).Length $true
$configCopy = Copy-VerifiedConfig $source $nested $digest $true
if ([IO.File]::ReadAllText($binaryCopy) -ne 'verified data' -or [IO.File]::ReadAllText($configCopy) -ne 'verified data') { throw 'Protected copies differ' }
$installed = Join-Path $nested 'installed.exe'
Install-ExecutableAtomically $source $installed (Join-Path $nested 'temporary') (Join-Path $nested 'backup') (Get-BinaryHash $source) $true
if ([IO.File]::ReadAllText($installed) -ne 'verified data') { throw 'Protected installation differs' }
[IO.File]::WriteAllText($source, 'replacement')
Install-ExecutableAtomically $source $installed (Join-Path $nested 'temporary') (Join-Path $nested 'backup') (Get-BinaryHash $source) $true
if ([IO.File]::ReadAllText($installed) -ne 'replacement') { throw 'Protected replacement differs' }
$untrusted = Join-Path $env:ZDIRSTAT_TEST_ROOT 'untrusted'
[void] [IO.Directory]::CreateDirectory($untrusted)
$failed = $false
try { Ensure-AdminOnlyDirectory (Join-Path $untrusted 'child') } catch { $failed = $true }
if (!$failed -or (Test-Path -LiteralPath (Join-Path $untrusted 'child'))) { throw 'Created below an untrusted parent' }
"#;
    for shell in ["powershell.exe", "pwsh.exe"] {
        let root = temporary.path().join(shell);
        fs::create_dir(&root).unwrap();
        let result = Command::new(shell)
            .args(["-NoProfile", "-NonInteractive", "-Command", check])
            .env("ZDIRSTAT_PERMISSIONS_SCRIPT", &permissions)
            .env(
                "ZDIRSTAT_SERVICE_SCRIPT",
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("service/windows/service.ps1"),
            )
            .env("ZDIRSTAT_TEST_ROOT", root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_executable_install_preserves_colliding_files() {
    let temporary = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/service.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SERVICE_SCRIPT, [ref] $tokens, [ref] $errors)
if ($errors.Count) { throw 'Could not parse service script' }
$function = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Install-ExecutableAtomically' }, $true)
if (!$function) { throw 'Installer function not found' }
. ([scriptblock]::Create($function.Extent.Text))
$replace = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Replace-InstalledExecutable' }, $true)
if (!$replace) { throw 'Replacement function not found' }
. ([scriptblock]::Create($replace.Extent.Text))
$hash = $ast.Find({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Get-BinaryHash' }, $true)
if (!$hash) { throw 'Hash function not found' }
. ([scriptblock]::Create($hash.Extent.Text))
$source = Join-Path $env:ZDIRSTAT_TEST_ROOT 'source'
$destination = Join-Path $env:ZDIRSTAT_TEST_ROOT 'installed'
$temporary = Join-Path $env:ZDIRSTAT_TEST_ROOT 'temporary'
$backup = Join-Path $env:ZDIRSTAT_TEST_ROOT 'backup'
[IO.File]::WriteAllText($source, 'new')
[IO.File]::WriteAllText($destination, 'old')
[IO.File]::WriteAllText($temporary, 'other temporary')
[IO.File]::WriteAllText($backup, 'other backup')
$failed = $false
try { Install-ExecutableAtomically $source $destination $temporary $backup } catch { $failed = $true }
if (!$failed -or [IO.File]::ReadAllText($temporary) -ne 'other temporary' -or [IO.File]::ReadAllText($backup) -ne 'other backup' -or [IO.File]::ReadAllText($destination) -ne 'old') { throw 'Temporary collision changed existing files' }
[IO.File]::Delete($temporary)
$failed = $false
try { Install-ExecutableAtomically $source $destination $temporary $backup } catch { $failed = $true }
if (!$failed -or [IO.File]::Exists($temporary) -or [IO.File]::ReadAllText($backup) -ne 'other backup' -or [IO.File]::ReadAllText($destination) -ne 'old') { throw 'Backup collision changed existing files' }
[IO.File]::Delete($backup)
$failed = $false
try { Install-ExecutableAtomically $source $destination $temporary $backup 'incorrect-hash' } catch { $failed = $true }
if (!$failed -or [IO.File]::ReadAllText($destination) -ne 'old' -or [IO.File]::Exists($temporary) -or [IO.File]::Exists($backup)) { throw 'Hash mismatch changed the installed executable or left temporary files' }
Install-ExecutableAtomically $source $destination $temporary $backup
if ([IO.File]::ReadAllText($destination) -ne 'new' -or [IO.File]::Exists($temporary) -or [IO.File]::Exists($backup)) { throw 'Replacement failed' }
[IO.File]::Delete($destination)
Install-ExecutableAtomically $source $destination $temporary $backup
if ([IO.File]::ReadAllText($destination) -ne 'new' -or [IO.File]::Exists($temporary) -or [IO.File]::Exists($backup)) { throw 'Initial install failed' }
[IO.File]::WriteAllText($destination, 'old original')
function Replace-InstalledExecutable([string] $Temporary, [string] $Destination, [string] $Backup) {
    [IO.File]::Delete($Backup)
    [IO.File]::Move($Destination, $Backup)
    throw 'Simulated replacement failure after moving the original'
}
$failed = $false
try { Install-ExecutableAtomically $source $destination $temporary $backup } catch { $failed = $true }
if (!$failed -or [IO.File]::Exists($destination) -or [IO.File]::ReadAllText($backup) -ne 'old original' -or [IO.File]::ReadAllText($temporary) -ne 'new') { throw 'Replacement failure lost recovery files' }
"#;
    for shell in ["powershell.exe", "pwsh.exe"] {
        let root = temporary.path().join(shell);
        fs::create_dir(&root).unwrap();
        let result = Command::new(shell)
            .args(["-NoProfile", "-Command", check])
            .env("ZDIRSTAT_SERVICE_SCRIPT", &script)
            .env("ZDIRSTAT_TEST_ROOT", &root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[cfg(windows)]
#[test]
fn standard_program_files_passes_system_service_acl_preflight() {
    let permissions =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/permissions.ps1");
    let result = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            ". $env:ZDIRSTAT_PERMISSIONS_SCRIPT; Assert-AdminOnlyInstallPath $env:ProgramFiles",
        ])
        .env("ZDIRSTAT_PERMISSIONS_SCRIPT", permissions)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn system_install_acl_rejects_write_and_parent_replacement_rights() {
    let permissions =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("service/windows/permissions.ps1");
    let check = r#"
$ErrorActionPreference = 'Stop'
. $env:ZDIRSTAT_PERMISSIONS_SCRIPT
function Check-Rule($Rights, $Target, $ExpectedFailure) {
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $sid = [Security.Principal.SecurityIdentifier]::new('S-1-1-0')
    $rule = [Security.AccessControl.FileSystemAccessRule]::new($sid, $Rights, [Security.AccessControl.AccessControlType]::Allow)
    $acl.AddAccessRule($rule)
    $failed = $false
    try { Assert-AdminOnlyInstallAcl $acl 'fixture' $Target } catch { $failed = $true }
    if ($failed -ne $ExpectedFailure) { throw "Unexpected result for $Rights, target=$Target" }
}
Check-Rule ([Security.AccessControl.FileSystemRights]::WriteData) $true $true
Check-Rule ([Security.AccessControl.FileSystemRights]::ReadAndExecute) $true $false
Check-Rule ([Security.AccessControl.FileSystemRights]::WriteData) $false $false
Check-Rule ([Security.AccessControl.FileSystemRights]::DeleteSubdirectoriesAndFiles) $false $true
"#;
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", check])
        .env("ZDIRSTAT_PERMISSIONS_SCRIPT", permissions)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn stage_both_scopes_and_preserve_config_on_reinstall() {
    let temporary = tempfile::tempdir().unwrap();
    let binary = temporary.path().join("fake zdirstat");
    fs::write(&binary, b"staging copies this fixture without launching it").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    }

    for scope in ["system", "user"] {
        fs::write(&binary, b"initial executable").unwrap();
        let stage = temporary.path().join(format!("{scope} test & fixture"));
        let mut command = script();
        if cfg!(windows) {
            if scope == "system" {
                command.arg("-Install=system");
            } else {
                command.args(["-Install", "user"]);
            }
            command
                .arg("-Stage")
                .arg(&stage)
                .arg("-Binary")
                .arg(&binary);
        } else {
            command
                .arg(format!("--install={scope}"))
                .arg(format!("--stage={}", stage.display()))
                .arg(format!("--binary={}", binary.display()));
        }
        let configuration = stage.join("config/config.toml");
        for run in 0..2 {
            let result = command.output().unwrap();
            assert!(
                result.status.success(),
                "stage {scope}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("State staged"));
            #[cfg(unix)]
            assert!(
                String::from_utf8_lossy(&result.stdout)
                    .contains(&stage.join("state/logs").display().to_string())
            );
            if run == 0 {
                fs::write(&configuration, "# preserve me\n").unwrap();
                fs::write(&binary, b"updated executable").unwrap();
            }
        }
        let installed_binary = stage.join("bin").join(if cfg!(windows) {
            "zdirstat.exe"
        } else {
            "zdirstat"
        });
        assert_eq!(fs::read(installed_binary).unwrap(), b"updated executable");
        assert_eq!(
            fs::read_to_string(configuration).unwrap(),
            "# preserve me\n"
        );
        let definition = if cfg!(windows) {
            "service.json"
        } else if cfg!(target_os = "macos") {
            "gg.zfo.zdirstat.plist"
        } else {
            "zdirstat.service"
        };
        let definition_path = stage.join(definition);
        let definition = fs::read_to_string(&definition_path).unwrap();
        assert!(definition.contains("--service-scope") && definition.contains(scope));
        assert!(definition.contains(&format!("{scope} test")));
        if cfg!(windows) {
            assert!(definition.contains(if scope == "system" {
                "LocalSystem"
            } else {
                "Limited"
            }));
            if scope == "system" {
                let definition: serde_json::Value =
                    serde_json::from_str(definition.trim_start_matches('\u{feff}')).unwrap();
                assert_eq!(definition["Name"], "zdirstat");
            }
        } else if cfg!(target_os = "macos") {
            assert!(definition.contains("&amp; fixture"));
            assert_eq!(
                definition.contains("<key>UserName</key>"),
                scope == "system"
            );
            if scope == "system" {
                let reference = include_str!("../service/launchctl/gg.zfo.zdirstat.plist");
                for setting in [
                    "<key>LowPriorityIO</key><true/>",
                    "<key>Nice</key><integer>10</integer>",
                    "<key>Umask</key><integer>63</integer>",
                    "<key>ExitTimeOut</key><integer>45</integer>",
                    "<key>WorkingDirectory</key>",
                ] {
                    assert!(
                        reference.contains(setting) && definition.contains(setting),
                        "{setting}"
                    );
                }
            }
        } else {
            assert!(definition.contains("WorkingDirectory=/"));
            assert_eq!(
                definition.contains("WantedBy=multi-user.target"),
                scope == "system"
            );
            if scope == "system" {
                let reference = include_str!("../service/systemd/zdirstat.service");
                for setting in [
                    "CPUQuota=20%",
                    "CPUWeight=10",
                    "IOWeight=10",
                    "Nice=19",
                    "CPUSchedulingPolicy=idle",
                    "IOSchedulingClass=idle",
                    "NoNewPrivileges=yes",
                    "UMask=0077",
                ] {
                    assert!(
                        reference.contains(setting) && definition.contains(setting),
                        "{setting}"
                    );
                }
            } else {
                let reference = include_str!("../service/systemd/zdirstat-user.service");
                for setting in [
                    "CPUQuota=20%",
                    "CPUWeight=10",
                    "IOWeight=10",
                    "Nice=19",
                    "CPUSchedulingPolicy=idle",
                    "IOSchedulingClass=idle",
                    "NoNewPrivileges=yes",
                    "UMask=0077",
                ] {
                    assert!(
                        reference.contains(setting) && definition.contains(setting),
                        "{setting}"
                    );
                }
            }
            if let Ok(verification) = Command::new("systemd-analyze")
                .arg("verify")
                .arg(definition_path)
                .output()
            {
                assert!(
                    verification.status.success(),
                    "systemd definition: {}",
                    String::from_utf8_lossy(&verification.stderr)
                );
            }
        }
    }
}

#[test]
fn validated_reinstall_preserves_equivalent_and_custom_toml() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    let other = temporary.path().join("other");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&other).unwrap();
    let stage = temporary.path().join("stage");
    fs::create_dir_all(stage.join("config")).unwrap();
    let config = stage.join("config/config.toml");
    let candidate = temporary.path().join("candidate.toml");
    let encode = |path: &std::path::Path| serde_json::to_string(path.to_str().unwrap()).unwrap();
    let original = format!(
        "# keep custom settings\ndaemon = {{ roots = [{}], ntfs_mft = false }}\napi = {{ port = 8222 }}\n",
        encode(&root)
    );
    fs::write(&config, &original).unwrap();
    fs::write(
        &candidate,
        format!(
            "[daemon]\nroots = [{}]\nntfs_mft = false\n[api]\nport = 8118\n",
            encode(&root)
        ),
    )
    .unwrap();
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_zdirstat"));
    let run = |check_root: bool, check_method: bool, check_port: bool| {
        let mut command = script();
        if cfg!(windows) {
            command
                .args(["-Install", "system", "-Stage"])
                .arg(&stage)
                .arg("-Binary")
                .arg(binary)
                .arg("-Config")
                .arg(&candidate)
                .arg("-ValidateConfig");
            if check_root {
                command.arg("-CheckRoot");
            }
            if check_method {
                command.arg("-CheckMethod");
            }
            if check_port {
                command.arg("-CheckPort");
            }
        } else {
            command
                .arg("--install=system")
                .arg(format!("--stage={}", stage.display()))
                .arg(format!("--binary={}", binary.display()))
                .arg(format!("--config={}", candidate.display()))
                .arg("--validate-config");
            if check_root {
                command.arg("--check-root");
            }
            if check_method {
                command.arg("--check-method");
            }
            if check_port {
                command.arg("--check-port");
            }
        }
        command.env("OTEL_SDK_DISABLED", "true").output().unwrap()
    };
    let equivalent = run(true, true, false);
    assert!(
        equivalent.status.success(),
        "{}",
        String::from_utf8_lossy(&equivalent.stderr)
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert!(!run(true, true, true).status.success());
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    fs::write(
        &candidate,
        format!(
            "[daemon]\nroots = [{}]\nntfs_mft = false\n[api]\nport = 8222\n",
            encode(&root)
        ),
    )
    .unwrap();
    assert!(run(true, true, true).status.success());
    fs::write(
        &candidate,
        format!("[daemon]\nroots = [{}]\nntfs_mft = true\n", encode(&other)),
    )
    .unwrap();
    assert!(run(false, false, false).status.success());
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert!(!run(true, false, false).status.success());
    assert!(!run(false, true, false).status.success());
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    let installed = stage.join("bin").join(if cfg!(windows) {
        "zdirstat.exe"
    } else {
        "zdirstat"
    });
    fs::write(&installed, b"unchanged executable").unwrap();
    fs::write(&config, "[daemon\n").unwrap();
    assert!(!run(false, false, false).status.success());
    assert_eq!(fs::read(&installed).unwrap(), b"unchanged executable");
    assert_eq!(fs::read_to_string(&config).unwrap(), "[daemon\n");
}

#[cfg(unix)]
#[test]
fn make_install_and_uninstall_respect_prefix_arg_and_env() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let temporary = tempfile::tempdir().unwrap();
    let binary = temporary.path().join("zdirstat-fake");
    fs::write(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();

    // 1. PREFIX command-line argument
    let arg_prefix = temporary.path().join("arg-prefix");
    let install = Command::new("make")
        .current_dir(root)
        .arg("install")
        .arg(format!("PREFIX={}", arg_prefix.display()))
        .arg(format!("BINARY={}", binary.display()))
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(arg_prefix.join("bin/zdirstat").is_file());
    if cfg!(target_os = "linux") {
        let unit =
            fs::read_to_string(arg_prefix.join("lib/systemd/system/zdirstat.service")).unwrap();
        assert!(unit.contains(&format!("{}/lib/zdirstat", arg_prefix.display())));
        assert!(unit.contains("CPUQuota=20%"));
        assert!(unit.contains("CPUSchedulingPolicy=idle"));
        assert!(
            arg_prefix
                .join("lib/systemd/user/zdirstat.service")
                .is_file()
        );
    }
    let uninstall = Command::new("make")
        .current_dir(root)
        .arg("uninstall")
        .arg(format!("PREFIX={}", arg_prefix.display()))
        .output()
        .unwrap();
    assert!(
        uninstall.status.success(),
        "{}",
        String::from_utf8_lossy(&uninstall.stderr)
    );
    assert!(!arg_prefix.join("bin/zdirstat").exists());
    assert!(
        !arg_prefix
            .join("lib/systemd/system/zdirstat.service")
            .exists()
    );
    assert!(
        !arg_prefix
            .join("lib/systemd/user/zdirstat.service")
            .exists()
    );

    // 2. PREFIX environment variable
    let env_prefix = temporary.path().join("env-prefix");
    let install_env = Command::new("make")
        .current_dir(root)
        .arg("install")
        .arg(format!("BINARY={}", binary.display()))
        .env("PREFIX", &env_prefix)
        .output()
        .unwrap();
    assert!(
        install_env.status.success(),
        "{}",
        String::from_utf8_lossy(&install_env.stderr)
    );
    assert!(env_prefix.join("bin/zdirstat").is_file());
    let uninstall_env = Command::new("make")
        .current_dir(root)
        .arg("uninstall")
        .env("PREFIX", &env_prefix)
        .output()
        .unwrap();
    assert!(
        uninstall_env.status.success(),
        "{}",
        String::from_utf8_lossy(&uninstall_env.stderr)
    );
    assert!(!env_prefix.join("bin/zdirstat").exists());
}

mod extensive {
    use super::*;
    use std::{
        io,
        net::{Ipv4Addr, TcpListener},
        path::{Path, PathBuf},
        process::Output,
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    fn system_script() -> Command {
        if cfg!(windows) {
            return script();
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut command = Command::new("sudo");
        command
            .args(["-n", "sh"])
            .arg(root.join("scripts/service.sh"));
        command
    }

    struct Instance {
        name: String,
        config: PathBuf,
        root: PathBuf,
        port: u16,
        cleanup: bool,
    }

    impl Instance {
        fn invoke(&self, verb: &str) -> Output {
            let binary = env!("CARGO_BIN_EXE_zdirstat");
            if cfg!(windows) {
                if verb == "status" {
                    return system_script()
                        .args(["-Status", "-Scope", "system", "-Name", &self.name])
                        .output()
                        .unwrap();
                }
                let mut command = Command::new(binary);
                command.args([
                    "service",
                    if verb == "remove" { "uninstall" } else { verb },
                    "--system",
                    "--name",
                    &self.name,
                ]);
                if verb == "install" {
                    command
                        .args(["--start=false", "--root"])
                        .arg(&self.root)
                        .args(["--port", &self.port.to_string(), "--scan-method", "walk"]);
                }
                command.output().unwrap()
            } else {
                let mut command = system_script();
                if verb == "install" {
                    command
                        .args(["--install=system", &format!("--binary={binary}")])
                        .arg(format!("--config={}", self.config.display()));
                } else {
                    command.args([format!("--{verb}"), "--scope=system".into()]);
                }
                command.arg(format!("--name={}", self.name));
                command.output().unwrap()
            }
        }

        fn run(&self, verb: &str) -> String {
            let output = self.invoke(verb);
            let stdout = String::from_utf8_lossy(&output.stdout);
            #[cfg(target_os = "linux")]
            let diagnostics = if !output.status.success() {
                let unit = format!("{}.service", self.name);
                let data = format!("/var/lib/zdirstat/{}", self.name);
                let logs = format!("{data}/logs");
                let config = format!("/etc/zdirstat/{}/config.toml", self.name);
                let collect = |program: &str, args: &[&str]| {
                    Command::new("sudo")
                        .arg("-n")
                        .arg(program)
                        .args(args)
                        .output()
                        .map(|result| {
                            format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&result.stdout),
                                String::from_utf8_lossy(&result.stderr)
                            )
                        })
                        .unwrap_or_else(|error| error.to_string())
                };
                format!(
                    "\nSystemd status:\n{}\nRecent journal:\n{}\nService logs:\n{}\nData path permissions:\n{}\nConfig path permissions:\n{}",
                    collect("systemctl", &["--no-pager", "--full", "status", &unit]),
                    collect("journalctl", &["--no-pager", "-n", "80", "-u", &unit]),
                    collect(
                        "find",
                        &[
                            &logs,
                            "-maxdepth",
                            "1",
                            "-type",
                            "f",
                            "-name",
                            "service.*.log",
                            "-exec",
                            "tail",
                            "-c",
                            "4096",
                            "--",
                            "{}",
                            "+"
                        ]
                    ),
                    collect("namei", &["-l", &data]),
                    collect("namei", &["-l", &config]),
                )
            } else {
                String::new()
            };
            #[cfg(not(target_os = "linux"))]
            let diagnostics = "";
            assert!(
                output.status.success(),
                "{verb} failed:\n{stdout}\n{}{diagnostics}",
                String::from_utf8_lossy(&output.stderr),
            );
            stdout.into_owned()
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            if !self.cleanup {
                return;
            }
            let output = self.invoke("remove");
            if output.status.success() {
                return;
            }
            eprintln!(
                "disposable service cleanup: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn fixture() -> io::Result<tempfile::TempDir> {
        let base = if cfg!(windows) {
            PathBuf::from(
                std::env::var_os("PUBLIC").ok_or_else(|| io::Error::other("PUBLIC unavailable"))?,
            )
        } else {
            PathBuf::from("/tmp")
        };
        let fixture = tempfile::Builder::new()
            .prefix("zdirstat service ")
            .tempdir_in(base)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o755))?;
        }
        if cfg!(windows) {
            let grant = Command::new("icacls.exe")
                .arg(fixture.path())
                .args(["/grant", "*S-1-5-19:(OI)(CI)RX"])
                .output()?;
            if !grant.status.success() {
                return Err(io::Error::other(format!(
                    "could not grant fixture access to LocalService: {}",
                    String::from_utf8_lossy(&grant.stderr)
                )));
            }
        }
        Ok(fixture)
    }

    fn ready_pid(report: &str) -> &str {
        report
            .lines()
            .find_map(|line| line.strip_prefix("State ready | PID "))
            .and_then(|line| line.split_once(" | "))
            .expect("expected probe to report the owning PID")
            .0
    }

    #[test]
    #[ignore = "extensive"]
    fn system_service_lifecycle() {
        if std::env::var_os("ZDIRSTAT_TEST_SYSTEM_SERVICE").is_none() {
            return;
        }
        let fixture = fixture().unwrap();
        let directory = dunce::canonicalize(fixture.path()).unwrap();
        let root = directory.join("scan this tree");
        fs::create_dir(&root).unwrap();
        let file = root.join("data");
        fs::write(&file, b"123456789").unwrap();
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let endpoint = format!("http://127.0.0.1:{port}");
        let config = directory.join("service config.toml");
        let root_literal = serde_json::to_string(root.to_str().unwrap()).unwrap();
        fs::write(
            &config,
            format!("[daemon]\nroots = [{root_literal}]\n[api]\nport = {port}\n"),
        )
        .unwrap();
        let when = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut service = Instance {
            name: format!("zdirstat-test-{when}-{}", std::process::id()),
            config,
            root: root.clone(),
            port,
            cleanup: true,
        };
        assert!(service.run("install").contains("State installed"));
        assert!(service.run("install").contains("State installed"));
        let first = service.run("start");
        assert_eq!(ready_pid(&first), ready_pid(&service.run("start")));
        let status = service.run("status");
        assert!(status.contains("system"));
        assert!(status.contains("running") || status.contains("Running"));
        let map = |size: &str| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
                    .args([
                        "--indexed",
                        "--endpoint",
                        &endpoint,
                        "--metric",
                        "apparent",
                        "--color",
                        "never",
                    ])
                    .arg(&root)
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let partial_size = size.replace(" B", "+ B");
                if output.status.success()
                    && (stdout.contains(size) || stdout.contains(&partial_size))
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "expected apparent bytes {size}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                thread::sleep(Duration::from_millis(80));
            }
        };
        map("9 B");
        service.run("stop");
        fs::write(file, b"12345678901234567").unwrap();
        let second = service.run("restart");
        assert_ne!(ready_pid(&first), ready_pid(&second));
        map("17 B");
        assert!(service.run("remove").contains("State removed"));
        service.cleanup = false;
        assert!(!service.invoke("status").status.success());
    }
}
