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

#[test]
fn atomically_replacing_config_preserves_its_explicit_windows_dacl() {
    let fixture = Fixture::new();
    Fixture::write(&fixture.user, "# preserve permissions\nallowed = false\n");
    let original_acl = access(&fixture.user, &[]);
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
    let protected_acl = access(&fixture.user, &[]);
    assert_ne!(
        protected_acl, original_acl,
        "fixture should differ from its inherited ACL"
    );

    let mut draft = fixture.config.open(Scope::User).unwrap();
    draft
        .stage(Change::Edit(key("allowed"), true.into()))
        .unwrap();
    draft.save().unwrap();
    assert_eq!(access(&fixture.user, &[]), protected_acl);
    assert_eq!(
        fs::read_to_string(&fixture.user).unwrap(),
        "# preserve permissions\nallowed = true\n"
    );
}
