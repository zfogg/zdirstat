use std::{fs, path::Path, process::Command};

use zdirstat::config::{Change, Scope};

use super::{Fixture, key};

fn access(path: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("icacls.exe")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

fn read_dacl(path: &Path) -> String {
    let output = Command::new("pwsh")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $ErrorActionPreference = 'Stop'
            $acl = Get-Acl -LiteralPath $env:ZDIRSTAT_ACL_TEST_FILE
            [Console]::WriteLine($acl.AreAccessRulesProtected)
            [Console]::WriteLine($acl.GetSecurityDescriptorSddlForm('Access'))
            $acl.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]) |
                ForEach-Object { [Console]::WriteLine($_.IdentityReference.Value) }
        "#,
        ])
        .env("ZDIRSTAT_ACL_TEST_FILE", path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn atomically_replacing_config_preserves_its_explicit_windows_dacl() {
    let fixture = Fixture::new();
    Fixture::write(&fixture.user, "# preserve permissions\nallowed = false\n");
    let original_acl = read_dacl(&fixture.user);
    let who = Command::new("whoami.exe")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    assert!(who.status.success(), "{who:?}");
    let text = String::from_utf8_lossy(&who.stdout);
    let sid = text.trim().rsplit(',').next().unwrap().trim_matches('"');
    assert!(sid.starts_with("S-1-"), "{text}");
    access(&fixture.user, &["/grant:r", &format!("*{sid}:(F)")]);
    access(&fixture.user, &["/inheritance:r"]);
    // A null SID never authorizes anyone. Its explicit ACE makes the test
    // distinct even on CI volumes that already disable ACL inheritance.
    access(&fixture.user, &["/grant", "*S-1-0-0:(R)"]);
    let protected_acl = read_dacl(&fixture.user);
    assert_ne!(
        protected_acl, original_acl,
        "fixture should differ from its inherited ACL"
    );
    assert_eq!(
        protected_acl.lines().next(),
        Some("True"),
        "{protected_acl}"
    );
    assert!(
        protected_acl.lines().any(|line| line == "S-1-0-0"),
        "{protected_acl}"
    );

    let mut draft = fixture.config.open(Scope::User).unwrap();
    draft
        .stage(Change::Edit(key("allowed"), true.into()))
        .unwrap();
    draft.save().unwrap();
    assert_eq!(read_dacl(&fixture.user), protected_acl);
    assert_eq!(
        fs::read_to_string(&fixture.user).unwrap(),
        "# preserve permissions\nallowed = true\n"
    );
}
