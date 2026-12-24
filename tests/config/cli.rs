use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

use serde_json::Value;
use tempfile::TempDir;

struct Cli {
    _temp: TempDir,
    cwd: PathBuf,
    home: PathBuf,
    data: PathBuf,
}

impl Cli {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("repo/subdir");
        let home = temp.path().join("home");
        let data = temp.path().join("data");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(cwd.parent().unwrap().join(".git"), "gitdir: fixture").unwrap();
        Self {
            _temp: temp,
            cwd,
            home,
            data,
        }
    }

    fn command(&self, exe: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(exe);
        command
            .current_dir(&self.cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", self.home.join(".config"))
            .env("LOCALAPPDATA", self.home.join("AppData/Local"))
            .env("TEMP", self._temp.path())
            .env("TMP", self._temp.path())
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("APPDATA", self.home.join(".config"))
            .env("LOCALAPPDATA", self.home.join(".local"))
            .env("PROGRAMDATA", &self.data)
            .env("NO_COLOR", "1")
            .env_remove("ZDIRSTAT_VIM_KEYS");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_zdirstat"))
            .args(args)
            .output()
            .unwrap()
    }
}

fn successful(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stdout.contains(&27),
        "redirected output contains ANSI controls"
    );
    String::from_utf8(output.stdout).unwrap()
}

fn failed(output: Output, message: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{output:?}"
    );
}

#[test]
fn binary_crud_and_json_on_pipes() {
    let cli = Cli::new();
    let mut scopes = vec![
        ("user", cli.home.join(".config/zdirstat/config.toml")),
        ("repo", cli.cwd.parent().unwrap().join(".zdirstat.toml")),
        ("./user", cli.cwd.join("user")),
    ];
    if cfg!(windows) {
        scopes.push(("system", cli.data.join("zdirstat/config.toml")));
    }
    for (scope, file) in scopes {
        let output = successful(cli.run(&["config", "--config", scope, "create", "--dry-run"]));
        assert!(output.contains("Preview") && !file.exists());
        successful(cli.run(&["config", "create", "--config", scope]));
        failed(
            cli.run(&["config", "create", "--config", scope]),
            "already exists",
        );
        successful(cli.run(&[
            "config",
            "create",
            r#"profiles."build cache".roots"#,
            "--value",
            r#"["/tmp"]"#,
            "--config",
            scope,
        ]));
        successful(cli.run(&[
            "config",
            "create",
            r"cache\.ci.time",
            "--value",
            "1979-05-27T07:32:00Z",
            "--config",
            scope,
        ]));
        successful(cli.run(&[
            "config",
            "edit",
            r#"profiles."build cache".roots"#,
            "--value",
            r#"[{ path = "/build", tag = 1.0 }]"#,
            "--config",
            scope,
        ]));
        successful(cli.run(&[
            "config", "create", "negative", "--value", "-18", "--config", scope,
        ]));
        let json = successful(cli.run(&["config", "--format", "json", "list", "--config", scope]));
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["settings"].as_array().unwrap().len(), 4);
        assert_eq!(
            parsed["settings"][0]["segments"],
            serde_json::json!(["cache.ci", "time"])
        );
        assert_eq!(
            parsed["settings"][0]["effective"]["type"],
            "offset-date-time"
        );
        let output =
            successful(cli.run(&["config", "get", r#""cache.ci".time"#, "--config", scope]));
        assert!(
            output.contains(r"cache\.ci.time: 1979-05-27T07:32:00Z"),
            "{output}"
        );
        assert!(
            output.contains(
                dunce::canonicalize(&file)
                    .unwrap()
                    .to_string_lossy()
                    .as_ref()
            ),
            "{output}"
        );
        successful(cli.run(&["config", "delete", r"cache\.ci.time", "--config", scope]));
        failed(
            cli.run(&["config", "get", r"cache\.ci.time", "--config", scope]),
            "Unknown setting",
        );
        failed(
            cli.run(&["config", "delete", "--file", "--config", scope]),
            "Confirm removal",
        );
        successful(cli.run(&["config", "delete", "--file", "--dry-run", "--config", scope]));
        assert!(file.exists());
        successful(cli.run(&["config", "delete", "--file", "--yes", "--config", scope]));
        assert!(!file.exists());
    }
}

#[test]
fn binary_precedence_errors_and_shell_help() {
    let cli = Cli::new();
    let help = successful(cli.run(&["config", "--help"]));
    for label in [
        "create",
        "edit",
        "list",
        "get",
        "delete",
        "--config",
        "--dry-run",
        "--vim-bindings",
    ] {
        assert!(help.contains(label), "{label}: {help}");
    }
    fs::write(cli.cwd.join(".env"), "ZDIRSTAT_VIM_KEYS=on\n").unwrap();
    successful(cli.run(&["config", "create", "vimBindings", "--value", "false"]));
    let output = successful(cli.run(&["config", "get", "vimBindings"]));
    assert!(
        output.contains("vimBindings: true")
            && output.contains("dotenv")
            && output.contains("TOML: false")
    );
    let output = successful(cli.run(&["config", "get", "vimBindings", "--vim-keys=false"]));
    assert!(output.contains("vimBindings: false") && output.contains("command line"));
    failed(
        cli.run(&["config", "create", "broken.", "--value", "'val'"]),
        "byte",
    );
    failed(
        cli.run(&["config", "edit", "vimBindings", "--value", "'true'"]),
        "TOML boolean",
    );
    failed(
        cli.run(&["config", "edit", "vimBindings", "--value", "["]),
        "Invalid TOML value",
    );
    fs::write(cli.cwd.join("blocked"), "entry = 1").unwrap();
    failed(
        cli.run(&["config", "create", "--config", "blocked/thing"]),
        "config",
    );
    let file = cli.home.join(".config/zdirstat/config.toml");
    let permissions = fs::metadata(&file).unwrap().permissions();
    let mut readonly = permissions.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&file, readonly).unwrap();
    failed(
        cli.run(&["config", "edit", "vimBindings", "--value", "true"]),
        "read-only",
    );
    fs::set_permissions(&file, permissions).unwrap();
    assert!(
        fs::read_to_string(file)
            .unwrap()
            .contains("vimBindings = false")
    );
}

#[test]
fn native_shells_pass_literal_inner_quotes_and_escaped_dots() {
    let cli = Cli::new();
    successful(cli.run(&[
        "config",
        "create",
        r#"profiles."build cache".roots"#,
        "--value",
        "[]",
    ]));
    successful(cli.run(&["config", "create", r"cache\.ci.enabled", "--value", "true"]));
    #[cfg(windows)]
    let output = cli.command("pwsh").args([
        "-NoProfile", "-NonInteractive", "-Command",
        r#"$PSNativeCommandArgumentPassing = 'Standard'; & $env:ZDIRSTAT_TEST_EXE config get 'profiles."build cache".roots'; if ($LASTEXITCODE) { exit $LASTEXITCODE }; & $env:ZDIRSTAT_TEST_EXE config get 'cache\.ci.enabled'; exit $LASTEXITCODE"#,
    ]).env("ZDIRSTAT_TEST_EXE", env!("CARGO_BIN_EXE_zdirstat")).output().unwrap();
    #[cfg(unix)]
    let output = cli.command("sh").args([
        "-c", r#""$1" config get 'profiles."build cache".roots' && "$1" config get 'cache\.ci.enabled'"#,
        "config-test", env!("CARGO_BIN_EXE_zdirstat"),
    ]).output().unwrap();
    let output = successful(output);
    assert!(
        output.contains(r#"profiles."build cache".roots: []"#),
        "{output}"
    );
    assert!(output.contains(r"cache\.ci.enabled: true"), "{output}");
}

#[test]
fn legacy_configs_remain_available_and_conflicts_require_a_specific_file() {
    let cli = Cli::new();
    let legacy = cli.home.join(".config/zwindirstat/config.toml");
    let canonical = cli.home.join(".config/zdirstat/config.toml");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, "# old config\nvimBindings = true\n").unwrap();
    let read = successful(cli.run(&["config", "get", "vimBindings"]));
    assert!(read.contains("vimBindings: true") && read.contains("zwindirstat"));
    assert!(!canonical.exists());
    fs::create_dir_all(canonical.parent().unwrap()).unwrap();
    fs::write(&canonical, "vimBindings = false\n").unwrap();
    failed(cli.run(&["config", "list"]), "Both legacy config");
    for (path, value) in [(&legacy, "true"), (&canonical, "false")] {
        let result = successful(cli.run(&[
            "config",
            "get",
            "vimBindings",
            "--config",
            path.to_str().unwrap(),
        ]));
        assert!(result.contains(&format!("vimBindings: {value}")));
    }
    assert_eq!(
        fs::read_to_string(legacy).unwrap(),
        "# old config\nvimBindings = true\n"
    );
    assert_eq!(
        fs::read_to_string(canonical).unwrap(),
        "vimBindings = false\n"
    );
}

#[test]
fn repo_scope_without_a_repository_reports_its_launch_directory() {
    let cli = Cli::new();
    let cwd = cli._temp.path();
    let output = cli
        .command(env!("CARGO_BIN_EXE_zdirstat"))
        .current_dir(cwd)
        .args(["config", "list", "--config", "repo"])
        .output()
        .unwrap();
    failed(output, "Cannot locate the repository root");
}
