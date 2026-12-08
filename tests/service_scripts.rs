use std::{fs, process::Command};

fn script() -> Command {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    if cfg!(windows) {
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-File"])
            .arg(root.join("scripts/service.ps1"));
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
            if run == 0 {
                fs::write(&configuration, "# preserve me\n").unwrap();
            }
        }
        assert_eq!(
            fs::read_to_string(configuration).unwrap(),
            "# preserve me\n"
        );
        let definition = if cfg!(windows) {
            "service.json"
        } else if cfg!(target_os = "macos") {
            "com.zfogg.zdirstat.zdirstat.plist"
        } else {
            "zdirstat.service"
        };
        let definition_path = stage.join(definition);
        let definition = fs::read_to_string(&definition_path).unwrap();
        assert!(definition.contains("--service-scope") && definition.contains(scope));
        assert!(definition.contains(&format!("{scope} test")));
        if cfg!(windows) {
            assert!(definition.contains(if scope == "system" {
                "LocalService"
            } else {
                "Limited"
            }));
        } else if cfg!(target_os = "macos") {
            assert!(definition.contains("&amp; fixture"));
            assert_eq!(
                definition.contains("<key>UserName</key>"),
                scope == "system"
            );
        } else {
            assert!(definition.contains("WorkingDirectory=/"));
            assert_eq!(
                definition.contains("WantedBy=multi-user.target"),
                scope == "system"
            );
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
