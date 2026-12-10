use std::{io::Write, path::PathBuf, process::Command as ProcessCommand};

use clap_builder::{Arg, ArgAction, ArgMatches, Command, builder::PathBufValueParser};
use zdirstat::daemon::service::{RunError, RunResult};

fn boolean(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .num_args(0..=1)
        .require_equals(true)
        .default_missing_value("true")
        .value_parser(clap_builder::value_parser!(bool))
        .action(ArgAction::Set)
}

pub fn command() -> Command {
    let scope = |command: Command| {
        command
            .arg(
                boolean("user")
                    .conflicts_with("system")
                    .help("Manage the current user's service"),
            )
            .arg(
                boolean("system")
                    .conflicts_with("user")
                    .help("Manage the system service (default)"),
            )
    };
    let install = scope(Command::new("install").about("Install the managed index and API"))
        .arg(crate::ntfs_flag(false))
        .arg(Arg::new("fast-initial-scan").long("fast-initial-scan").action(ArgAction::SetTrue)
            .help("Do not limit disk activity during the first complete service scan"))
        .arg(boolean("start").default_value("true").help("Start after installation"))
        .arg(Arg::new("root").long("root").value_parser(PathBufValueParser::new())
            .help("Directory to index (defaults to the filesystem root for system scope, or home for user scope)"));
    #[cfg(windows)]
    let install = install.arg(
        Arg::new("system-install-dir")
            .long("system-install-dir")
            .value_parser(PathBufValueParser::new())
            .help(
                "Directory for the system executable [default: C:\\Program Files\\zdirstat\\bin]",
            ),
    );
    let mut command = crate::daemon_cli::command()
        .name("service")
        .about("Run or manage the combined index and API service")
        .subcommand(install);
    for verb in ["start", "stop", "restart", "uninstall"] {
        command = command.subcommand(scope(Command::new(verb)));
    }
    command
}

fn scope(matches: &ArgMatches) -> &'static str {
    if matches.get_one::<bool>("user").copied().unwrap_or(false)
        || matches.get_one::<bool>("system").copied() == Some(false)
    {
        "user"
    } else {
        "system"
    }
}

pub fn run(matches: &ArgMatches) -> RunResult {
    let Some((verb, options)) = matches.subcommand() else {
        return crate::daemon_cli::run(matches);
    };
    if !matches!(verb, "install" | "start" | "stop" | "restart" | "uninstall") {
        return crate::daemon_cli::run(matches);
    }
    let scope = scope(options);
    if scope == "system" && !crate::local_input::is_elevated()? {
        #[cfg(windows)]
        return Err("System service operations require elevation. Press Windows+X, then A, approve the prompt, and rerun this command in the Administrator terminal. Sudo for Windows may also be used if enabled.".into());
        #[cfg(not(windows))]
        return Err(
            "System service operations require elevation. Rerun this command with sudo.".into(),
        );
    }
    #[cfg(windows)]
    if verb == "install"
        && scope == "user"
        && options.get_one::<PathBuf>("system-install-dir").is_some()
    {
        return Err("--system-install-dir applies only to system scope".into());
    }
    let mut config = None;
    if verb == "install" && scope == "user" && crate::local_input::is_elevated()? {
        return Err("Install a user service from the intended unelevated user account so its root can be checked with the same permissions.".into());
    }
    if verb == "install" {
        let root = options
            .get_one::<PathBuf>("root")
            .cloned()
            .unwrap_or_else(|| {
                if scope == "system" {
                    #[cfg(windows)]
                    {
                        PathBuf::from(r"C:\")
                    }
                    #[cfg(not(windows))]
                    {
                        PathBuf::from("/")
                    }
                } else {
                    std::env::home_dir().unwrap_or_default()
                }
            });
        let root = crate::local_input::resolve_directory(&root)?;
        // User services run without elevation even when their installer is elevated.
        if scope == "user" && crate::local_input::is_filesystem_root(&root)? {
            return Err(
                "A user service cannot index a filesystem root; use an elevated system service."
                    .into(),
            );
        }
        std::fs::read_dir(&root).map_err(|e| format!("cannot read service root {root:?}: {e}"))?;
        // Listing a directory does not necessarily grant permission to traverse it.
        std::fs::metadata(root.join("."))
            .map_err(|e| format!("cannot traverse service root {root:?}: {e}"))?;
        let root = root
            .to_str()
            .ok_or("service root must be representable in TOML")?;
        let mut file = tempfile::NamedTempFile::new()?;
        let mut document = toml_edit::DocumentMut::new();
        let mut roots = toml_edit::Array::new();
        roots.push(root);
        document["daemon"]["roots"] = toml_edit::value(roots);
        if let Some(method) = options.get_one::<String>("scan-method") {
            document["daemon"]["ntfs_mft"] = toml_edit::value(method == "mft");
        }
        if options.get_flag("fast-initial-scan") {
            document["daemon"]["fast_initial_scan"] = toml_edit::value(true);
        }
        document["api"]["port"] = toml_edit::value(8118);
        write!(file, "{document}")?;
        file.flush()?;
        config = Some(file.into_temp_path());
    }
    let mut script = tempfile::Builder::new()
        .suffix(if cfg!(windows) { ".ps1" } else { ".sh" })
        .tempfile()?;
    #[cfg(windows)]
    let source = concat!(
        include_str!("../service/windows/permissions.ps1"),
        "\n",
        include_str!("../service/windows/service.ps1"),
    );
    #[cfg(not(windows))]
    let source = include_str!("../scripts/service.sh");
    script.write_all(source.as_bytes())?;
    script.flush()?;
    let script = script.into_temp_path();
    #[cfg(windows)]
    let mut child = {
        let mut child = ProcessCommand::new("powershell.exe");
        child
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&*script);
        if verb == "install" {
            child
                .arg("-Install")
                .arg(scope)
                .arg("-Binary")
                .arg(std::env::current_exe()?)
                .arg("-Config")
                .arg(&**config.as_ref().unwrap());
            if let Some(directory) = options.get_one::<PathBuf>("system-install-dir") {
                child.arg("-InstallDir").arg(directory);
            }
        } else {
            child
                .arg(match verb {
                    "start" => "-Start",
                    "stop" => "-Stop",
                    "restart" => "-Restart",
                    _ => "-Remove",
                })
                .arg("-Scope")
                .arg(scope);
        }
        child
    };
    #[cfg(not(windows))]
    let mut child = {
        let mut child = ProcessCommand::new("sh");
        child.arg(&*script);
        if verb == "install" {
            child
                .arg(format!("--install={scope}"))
                .arg(format!("--binary={}", std::env::current_exe()?.display()))
                .arg(format!("--config={}", config.as_ref().unwrap().display()));
            if scope == "system" {
                child.arg("--run-as=root");
            }
        } else {
            child
                .arg(format!(
                    "--{}",
                    if verb == "uninstall" { "remove" } else { verb }
                ))
                .arg(format!("--scope={scope}"));
        }
        child
    };
    let status = child.status()?;
    if !status.success() {
        return Err(format!("service {verb} failed ({status})").into());
    }
    if verb == "install" && *options.get_one::<bool>("start").unwrap() {
        // Invoke the same implementation so status and failure handling are identical.
        return execute_start(scope);
    }
    Ok(())
}

fn execute_start(scope: &str) -> Result<(), RunError> {
    let status = ProcessCommand::new(std::env::current_exe()?)
        .args([
            "service",
            "start",
            if scope == "user" {
                "--user"
            } else {
                "--system"
            },
        ])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("service installed, but start failed ({status})").into())
    }
}
