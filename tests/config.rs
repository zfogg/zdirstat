#[path = "config/cli.rs"]
mod cli;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "config/unix_acl.rs"]
mod unix_acl;
#[cfg(windows)]
#[path = "config/windows_acl.rs"]
mod windows_acl;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/windows_security.rs"]
mod windows_security;

use std::{fs, path::Path};

use tempfile::TempDir;
use zdirstat::{
    config::{Change, Config, KeyPath, Origin, Scope, ValueKind},
    util::env::Environment,
};

struct Fixture {
    _temp: TempDir,
    config: Config,
    user: std::path::PathBuf,
    system: std::path::PathBuf,
    repo: std::path::PathBuf,
    cwd: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let system = dir.join("system/config.toml");
        let user = dir.join("user/config.toml");
        let root = dir.join("repository");
        let cwd = root.join("deep");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(root.join(".git"), "gitdir: worktree").unwrap();
        let repo = root.join(".zdirstat.toml");
        let config = Config::new(
            cwd.clone(),
            system.clone(),
            Some(user.clone()),
            Environment::default(),
            None,
            true,
        );
        Self {
            _temp: temp,
            config,
            user,
            system,
            repo,
            cwd,
        }
    }

    fn write(path: &Path, data: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
}

fn key(input: &str) -> KeyPath {
    input.parse().unwrap()
}

#[test]
fn canonical_dotted_key_grammar() {
    for (input, canonical, segments) in [
        (
            r#"key1."key two".key3"#,
            r#"key1."key two".key3"#,
            vec!["key1", "key two", "key3"],
        ),
        (
            r#"profiles."cache.ci".roots"#,
            r"profiles.cache\.ci.roots",
            vec!["profiles", "cache.ci", "roots"],
        ),
        (
            r"profiles.cache\.ci.roots",
            r"profiles.cache\.ci.roots",
            vec!["profiles", "cache.ci", "roots"],
        ),
        (r#"".".x"#, r"\..x", vec![".", "x"]),
        (r#""".x"#, r#""".x"#, vec!["", "x"]),
        (
            r#"a."x\"\\♧"."a\u0001""#,
            r#"a."x\"\\♧"."a\u0001""#,
            vec!["a", "x\"\\♧", "a\u{1}"],
        ),
    ] {
        let path = key(input);
        assert_eq!(path.segments(), segments, "{input}");
        // The TOML encoder may vary hexadecimal escape casing.
        assert_eq!(
            path.to_string().to_lowercase(),
            canonical.to_lowercase(),
            "{input}"
        );
        assert_eq!(key(&path.to_string()), path);
    }
    for input in [
        "",
        "a.",
        ".a",
        "a..b",
        r"a\q",
        "a\\",
        r#"a."abc"#,
        r#""a"b"#,
        "a b",
        r#""a\q""#,
        "🦀",
        "a.\"🦀\"b",
    ] {
        let error = input.parse::<KeyPath>().unwrap_err().to_string();
        assert!(
            error.contains("byte ") && error.contains("build cache"),
            "{input} {error}"
        );
    }
}

#[test]
fn create_edit_list_get_delete_in_each_scope_preserve_the_document() {
    let fixture = Fixture::new();
    let path_scope = fixture.cwd.join("user");
    for (scope, path) in [
        (Scope::System, &fixture.system),
        (Scope::User, &fixture.user),
        (Scope::Repo, &fixture.repo),
        (Scope::parse("./user".as_ref()), &path_scope),
    ] {
        let mut draft = fixture.config.open(scope.clone()).unwrap();
        assert_eq!(
            draft.path(),
            dunce::canonicalize(fixture._temp.path())
                .unwrap()
                .join(path.strip_prefix(fixture._temp.path()).unwrap())
        );
        assert!(!draft.exists());
        draft.stage(Change::CreateFile).unwrap();
        assert!(!path.exists());
        draft.save().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "");
        assert!(draft.stage(Change::CreateFile).is_err());
        Fixture::write(
            path,
            "# file\r\nkeep = { a = 1, b = 2 }\r\nthing = 'old' # keep comment\r\n# trailing\r\n",
        );
        let mut draft = fixture.config.open(scope.clone()).unwrap();
        draft
            .stage(Change::Create(
                key(r#"profiles."build cache".roots"#),
                r#"["/srv/build"]"#.parse().unwrap(),
            ))
            .unwrap();
        draft
            .stage(Change::Create(key(r"cache\.ci.enabled"), true.into()))
            .unwrap();
        draft
            .stage(Change::Edit(
                key("thing"),
                "1979-05-27T07:32:00Z".parse().unwrap(),
            ))
            .unwrap();
        draft.stage(Change::Edit(key("keep.a"), 42.into())).unwrap();
        assert!(
            draft
                .stage(Change::Create(key("keep.a"), 0.into()))
                .is_err()
        );
        assert!(
            draft
                .stage(Change::Create(key("thing.child"), 0.into()))
                .is_err()
        );
        assert!(draft.stage(Change::Edit(key("missing"), 0.into())).is_err());
        draft.save().unwrap();
        let raw = fs::read_to_string(path).unwrap();
        assert!(
            raw.contains("thing = 1979-05-27T07:32:00Z # keep comment\r\n"),
            "{raw:?}"
        );
        assert!(raw.contains("# trailing\r\n"), "{raw:?}");
        assert!(raw.contains("keep = { a = 42, b = 2 }"), "{raw:?}");
        assert!(
            raw.contains(r#""cache.ci""#) && raw.contains(r#""build cache""#),
            "{raw:?}"
        );
        assert!(!raw.contains(r"\."), "{raw:?}");
        let mut draft = fixture.config.open(scope).unwrap();
        assert_eq!(
            draft
                .get(&key("thing"))
                .unwrap()
                .unwrap()
                .local
                .unwrap()
                .kind(),
            ValueKind::OffsetDateTime
        );
        assert!(draft.get(&key(r#"cache."ci""#)).unwrap().is_none());
        assert_eq!(
            draft
                .get(&key(r#""cache.ci".enabled"#))
                .unwrap()
                .unwrap()
                .local
                .unwrap()
                .value
                .as_bool(),
            Some(true)
        );
        assert!(
            draft
                .list()
                .unwrap()
                .iter()
                .any(|entry| entry.key == key("keep.b"))
        );
        draft.stage(Change::Delete(key("thing"))).unwrap();
        assert!(draft.get(&key("thing")).unwrap().is_none());
        draft.save().unwrap();
        assert!(!fs::read_to_string(path).unwrap().contains("thing"));
        draft.stage(Change::DeleteFile).unwrap();
        assert!(path.exists());
        draft.save().unwrap();
        assert!(!path.exists());
    }
}

#[test]
fn precedence_structural_shadowing_and_inherited_values() {
    let fixture = Fixture::new();
    Fixture::write(
        &fixture.system,
        "vimBindings = true\n[alpha]\nx = 1\ny = 2\n",
    );
    Fixture::write(
        &fixture.user,
        "alpha.x = 3\n[tui]\nvim_keys = false\n[empty]\n",
    );
    Fixture::write(&fixture.repo, "alpha.z = 5\n");
    let path = fixture.cwd.join("path.toml");
    Fixture::write(&path, "alpha = false\nvimBindings = true\n");
    let mut draft = fixture.config.open(Scope::File(path)).unwrap();
    let vim = key("vimBindings");
    assert!(matches!(
        draft.get(&vim).unwrap().unwrap().effective.unwrap().origin,
        Origin::File(Scope::File(_), _)
    ));
    let masked = draft.get(&key("alpha.x")).unwrap().unwrap();
    assert!(masked.effective.is_none());
    assert_eq!(masked.shadowed.unwrap().value.as_integer(), Some(3));
    assert!(
        draft
            .list()
            .unwrap()
            .iter()
            .any(|entry| entry.key == key("empty"))
    );
    draft.stage(Change::Delete(key("alpha"))).unwrap();
    draft.stage(Change::Delete(vim.clone())).unwrap();
    let inherited = draft.get(&vim).unwrap().unwrap().effective.unwrap();
    assert_eq!(inherited.value.as_bool(), Some(false));
    assert!(matches!(inherited.origin, Origin::File(Scope::User, _)));
    assert!(
        draft
            .get(&key("alpha"))
            .unwrap()
            .unwrap()
            .effective
            .unwrap()
            .value
            .as_inline_table()
            .is_some()
    );
    assert_eq!(
        draft
            .get(&key("alpha.x"))
            .unwrap()
            .unwrap()
            .effective
            .unwrap()
            .value
            .as_integer(),
        Some(3)
    );
    assert_eq!(
        draft
            .get(&key("alpha.z"))
            .unwrap()
            .unwrap()
            .effective
            .unwrap()
            .value
            .as_integer(),
        Some(5)
    );
    draft.save().unwrap();

    let mut draft = fixture.config.open(Scope::User).unwrap();
    draft
        .stage(Change::Edit(key("tui.vim_keys"), true.into()))
        .unwrap();
    draft.save().unwrap();
    let content = fs::read_to_string(fixture.user).unwrap();
    assert!(content.contains("vimBindings = true"));
    assert!(!content.contains("vim_keys"));
}

#[test]
fn aliases_are_typed_and_conflicts_are_local_to_one_file() {
    let fixture = Fixture::new();
    for bad in [
        "vimBindings = 'true'",
        "[tui]\nvim_keys = 0",
        "vimBindings = true\n[tui]\nvim_keys = false",
    ] {
        Fixture::write(&fixture.user, bad);
        let error = fixture.config.open(Scope::User).unwrap_err().to_string();
        assert!(error.contains("vimBindings") || error.contains("tui.vim_keys"));
        assert_eq!(fs::read_to_string(&fixture.user).unwrap(), bad);
    }
    Fixture::write(&fixture.user, "vimBindings = true\n[tui]\nvim_keys = true");
    let mut draft = fixture.config.open(Scope::User).unwrap();
    assert_eq!(
        draft
            .list()
            .unwrap()
            .iter()
            .filter(|entry| entry.key == key("vimBindings"))
            .count(),
        1
    );
    draft.stage(Change::Delete(key("vimBindings"))).unwrap();
    assert!(
        !draft
            .get(&key("vimBindings"))
            .unwrap()
            .unwrap()
            .effective
            .unwrap()
            .value
            .as_bool()
            .unwrap()
    );
}

#[test]
fn edit_conflicts_readonly_retry_and_save_as_preserve_unrelated_settings() {
    let fixture = Fixture::new();
    Fixture::write(&fixture.user, "# one\nname = 'original'\n");
    let mut draft = fixture.config.open(Scope::User).unwrap();
    let setting = key("name");
    draft
        .stage(Change::Edit(setting.clone(), "draft".into()))
        .unwrap();
    fs::write(
        &fixture.user,
        "# changed outside\nname = 'theirs'\nother = 2\n",
    )
    .unwrap();
    assert!(
        draft
            .save()
            .unwrap_err()
            .to_string()
            .contains("file changed")
    );
    assert!(draft.dirty());
    let mut reviewed = draft.retarget(Scope::User).unwrap();
    assert_eq!(
        reviewed.changes()[0]
            .before
            .as_ref()
            .unwrap()
            .value
            .as_str(),
        Some("theirs")
    );
    let original = fs::metadata(&fixture.user).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&fixture.user, readonly).unwrap();
    assert!(
        reviewed
            .save()
            .unwrap_err()
            .to_string()
            .contains("read-only")
    );
    fs::set_permissions(&fixture.user, original.clone()).unwrap();
    reviewed.save().unwrap();
    assert!(
        fs::read_to_string(&fixture.user)
            .unwrap()
            .contains("# changed outside")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&fixture.user).unwrap().permissions().mode(),
            original.mode()
        );
    }
    let path = fixture.cwd.join("save-as.toml");
    Fixture::write(&path, "# target\nname = 'target'\nother = 4\n");
    let mut save_as = draft.retarget(Scope::File(path.clone())).unwrap();
    assert_eq!(
        save_as.changes()[0].before.as_ref().unwrap().value.as_str(),
        Some("target")
    );
    assert!(fs::read_to_string(&path).unwrap().contains("'target'"));
    save_as.save().unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("other = 4"));
    assert!(draft.dirty());

    let path = fixture.cwd.join("new.toml");
    let mut missing = fixture.config.open(Scope::File(path.clone())).unwrap();
    missing.stage(Change::CreateFile).unwrap();
    Fixture::write(&path, "concurrent = true");
    assert!(missing.save().is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "concurrent = true");
}

#[test]
fn runtime_overrides_and_personal_default_do_not_enter_toml() {
    let fixture = Fixture::new();
    let dotenv = fixture.cwd.join(".env");
    Fixture::write(&dotenv, "ZDIRSTAT_VIM_KEYS=' OFF '\n");
    let make = |cli, process: Option<&str>, include_dotenv: bool| {
        let environment = Environment::from_process(
            process.map(|value| ("ZDIRSTAT_VIM_KEYS".into(), value.into())),
        );
        let environment = if include_dotenv {
            environment.with_dotenv(&dotenv).unwrap()
        } else {
            environment
        };
        Config::new(
            fixture.cwd.clone(),
            fixture.system.clone(),
            Some(fixture.user.clone()),
            environment,
            cli,
            false,
        )
    };
    Fixture::write(&fixture.repo, "vimBindings = true");
    assert!(
        make(None, None, false)
            .with_verified_personal(true)
            .vim_bindings()
            .unwrap()
    );
    assert!(!make(None, None, false).vim_bindings().unwrap());
    Fixture::write(&fixture.user, "vimBindings = true\n");
    assert!(make(None, None, false).vim_bindings().unwrap());
    assert!(!make(None, None, true).vim_bindings().unwrap());
    assert!(make(None, Some(" YES "), true).vim_bindings().unwrap());
    assert!(
        !make(Some(false), Some("private-invalid"), true)
            .vim_bindings()
            .unwrap()
    );
    let error = make(None, Some("private-invalid"), true)
        .vim_bindings()
        .unwrap_err()
        .to_string();
    assert!(error.contains("process environment") && !error.contains("private-invalid"));
    let mut draft = make(Some(false), None, true).open(Scope::User).unwrap();
    let vim = draft.get(&key("vimBindings")).unwrap().unwrap();
    assert!(matches!(vim.effective.unwrap().origin, Origin::CommandLine));
    assert_eq!(vim.saved.unwrap().value.as_bool(), Some(true));
    draft
        .stage(Change::Create(key("independent"), true.into()))
        .unwrap();
    draft.save().unwrap();
    assert!(
        fs::read_to_string(&fixture.user)
            .unwrap()
            .contains("vimBindings = true")
    );
    Fixture::write(&dotenv, "@invalid=private-text");
    let error = Environment::default()
        .with_dotenv(&dotenv)
        .unwrap_err()
        .to_string();
    assert!(!error.contains("private-text"));
}

#[test]
fn cooperating_writers_do_not_overwrite_each_others_changes() {
    let fixture = Fixture::new();
    Fixture::write(&fixture.user, "setting = 0\n");
    let mut left = fixture.config.open(Scope::User).unwrap();
    let mut right = left.clone();
    left.stage(Change::Edit(key("setting"), 1.into())).unwrap();
    right.stage(Change::Edit(key("setting"), 2.into())).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (left, right) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            left.save()
        });
        let second = scope.spawn(|| {
            barrier.wait();
            right.save()
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(left.is_ok(), right.is_ok());
    let expected = if left.is_ok() {
        "setting = 1\n"
    } else {
        "setting = 2\n"
    };
    assert_eq!(fs::read_to_string(fixture.user).unwrap(), expected);
    assert!(
        left.err()
            .or_else(|| right.err())
            .unwrap()
            .to_string()
            .contains("file changed")
    );
}

#[test]
fn toml_kinds_time_values_and_arrays_of_tables_keep_their_identity() {
    let fixture = Fixture::new();
    Fixture::write(
        &fixture.user,
        "[[jobs]]\nname = 'compile'\n[[jobs]]\nname = 'test'\n",
    );
    let mut draft = fixture.config.open(Scope::User).unwrap();
    for (name, raw, kind) in [
        ("str", r#""\tline\n""#, ValueKind::String),
        ("int", "-9_223_372_036_854_775_808", ValueKind::Integer),
        ("float", "-inf", ValueKind::Float),
        ("flag", "false", ValueKind::Boolean),
        ("date", "1979-05-27", ValueKind::LocalDate),
        ("time", "07:32:00", ValueKind::LocalTime),
        ("stamp", "1979-05-27T07:32:00", ValueKind::LocalDateTime),
        (
            "offset",
            "1979-05-27T07:32:00-07:00",
            ValueKind::OffsetDateTime,
        ),
        (
            "array",
            r#"[false, 1.0, "str", 1979-05-27]"#,
            ValueKind::Array,
        ),
        (
            "table",
            r#"{ "" = true, "a.b" = 'value' }"#,
            ValueKind::Table,
        ),
    ] {
        draft
            .stage(Change::Create(key(name), raw.parse().unwrap()))
            .unwrap();
        let entry = draft.get(&key(name)).unwrap().unwrap().effective.unwrap();
        assert_eq!(entry.kind(), kind);
        assert!(zdirstat::config::parse_value(&entry.toml()).is_ok());
    }
    assert!(draft.get(&key("jobs.0.name")).unwrap().is_none());
    assert_eq!(
        draft
            .get(&key("jobs"))
            .unwrap()
            .unwrap()
            .effective
            .unwrap()
            .kind(),
        ValueKind::Array
    );
    draft.save().unwrap();
    let raw = fs::read_to_string(&fixture.user).unwrap();
    assert!(raw.contains("[[jobs]]") && raw.contains("name = 'compile'"));
    let saved = fixture.config.open(Scope::User).unwrap();
    assert_eq!(
        saved
            .get(&key(r#"table."""#))
            .unwrap()
            .unwrap()
            .effective
            .unwrap()
            .value
            .as_bool(),
        Some(true)
    );
}

#[cfg(unix)]
#[test]
fn editing_a_symlink_preserves_it_and_confirmed_removal_preserves_its_target() {
    let fixture = Fixture::new();
    Fixture::write(&fixture.user, "item = false\n");
    let alias = fixture.cwd.join("preferences.toml");
    std::os::unix::fs::symlink(&fixture.user, &alias).unwrap();
    let mut draft = fixture.config.open(Scope::File(alias.clone())).unwrap();
    assert_ne!(draft.path(), draft.destination());
    draft.stage(Change::Edit(key("item"), true.into())).unwrap();
    draft.save().unwrap();
    assert!(fs::symlink_metadata(&alias).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&fixture.user).unwrap(), "item = true\n");
    draft.stage(Change::DeleteFile).unwrap();
    draft.save().unwrap();
    assert!(!alias.exists());
    assert_eq!(fs::read_to_string(&fixture.user).unwrap(), "item = true\n");
    draft.stage(Change::CreateFile).unwrap();
    draft.save().unwrap();
    assert!(!fs::symlink_metadata(&alias).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&alias).unwrap(), "");
    assert_eq!(fs::read_to_string(&fixture.user).unwrap(), "item = true\n");
}
