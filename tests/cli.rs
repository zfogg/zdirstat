use std::process::Command;

fn zdirstat() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zdirstat"))
}

#[test]
fn installed_entry_points_advertise_the_staged_syntax() {
    let root_help = zdirstat().arg("--help").output().unwrap();
    assert_eq!(root_help.status.code(), Some(0));
    let help = String::from_utf8(root_help.stdout).unwrap();
    assert_eq!(help.lines().next(), Some("Usage: zdirstat <COMMAND>"));
    for name in ["render", "tui"] {
        let syntax = format!("{name} --scan PATH");
        assert!(help.contains(&syntax));
        let command_help = zdirstat().args([name, "--help"]).output().unwrap();
        assert!(command_help.status.success());
        assert!(
            String::from_utf8(command_help.stdout)
                .unwrap()
                .contains(&syntax)
        );
    }
}

#[test]
fn production_commands_fail_with_diagnostics_and_no_data_output() {
    for name in ["render", "tui"] {
        let output = zdirstat()
            .args([name, "--scan", "example directory"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(&format!("{name} --scan")));
        assert!(error.contains("example directory"));
        assert!(error.contains("unavailable until M1 integration (#27)"));
    }

    for args in [
        &["render"][..],
        &["render", "--scan", "--fixture"],
        &["tui", "--scan", ""],
        &["tui", "--scan", "path", "unexpected"],
    ] {
        let output = zdirstat().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8(output.stderr).unwrap().contains("usage:"),
            "{args:?}"
        );
    }
}
