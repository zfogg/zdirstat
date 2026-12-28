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

#[cfg(not(windows))]
fn path_option(name: &str, path: &std::path::Path) -> std::ffi::OsString {
    let mut argument = std::ffi::OsString::from(name);
    argument.push(path.as_os_str());
    argument
}

fn service_name(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 40
        || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit()
        || !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit()
        || bytes
            .iter()
            .any(|byte| !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && *byte != b'-')
    {
        return Err(
            "service name must contain 1–40 lowercase letters, digits or internal hyphens".into(),
        );
    }
    Ok(value.to_owned())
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
            .arg(
                Arg::new("name")
                    .long("name")
                    .default_value("zdirstat")
                    .value_parser(service_name)
                    .help("Manage a named service instance"),
            )
    };
    let install = scope(Command::new("install").about("Install the managed index and API"))
        .arg(crate::ntfs_flag(false))
        .arg(boolean("start").default_value("true").help("Start after installation"))
        .arg(Arg::new("port").long("port").value_name("PORT")
            .value_parser(clap_builder::value_parser!(std::num::NonZeroU16))
            .help("API port [default: 8118]"))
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
    command = command.subcommand(
        Command::new("__validate-install-config")
            .hide(true)
            .arg(
                Arg::new("existing")
                    .long("existing")
                    .required(true)
                    .value_parser(PathBufValueParser::new()),
            )
            .arg(
                Arg::new("candidate")
                    .long("candidate")
                    .required(true)
                    .value_parser(PathBufValueParser::new()),
            )
            .arg(
                Arg::new("scope")
                    .long("scope")
                    .required(true)
                    .value_parser(["user", "system"]),
            )
            .arg(
                Arg::new("check-root")
                    .long("check-root")
                    .action(ArgAction::SetTrue),
            )
            .arg(
                Arg::new("check-method")
                    .long("check-method")
                    .action(ArgAction::SetTrue),
            )
            .arg(
                Arg::new("check-port")
                    .long("check-port")
                    .action(ArgAction::SetTrue),
            ),
    );
    command = command.subcommand(
        Command::new("__migrate-index")
            .hide(true)
            .arg(
                Arg::new("source-data")
                    .long("source-data")
                    .required(true)
                    .value_parser(PathBufValueParser::new()),
            )
            .arg(
                Arg::new("target-data")
                    .long("target-data")
                    .required(true)
                    .value_parser(PathBufValueParser::new()),
            )
            .arg(
                Arg::new("source-config")
                    .long("source-config")
                    .value_parser(PathBufValueParser::new()),
            )
            .arg(
                Arg::new("expected-config")
                    .long("expected-config")
                    .value_parser(PathBufValueParser::new()),
            ),
    );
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

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct InstallConfig {
    daemon: InstallDaemon,
    api: InstallApi,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct InstallApi {
    port: Option<u16>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct InstallDaemon {
    roots: Option<Vec<PathBuf>>,
    ntfs_mft: Option<bool>,
    index_file: Option<PathBuf>,
}

fn configured_install_roots(
    configured: Option<&[PathBuf]>,
    user: bool,
) -> Result<Vec<PathBuf>, RunError> {
    match configured {
        Some(roots) => roots
            .iter()
            .map(|root| {
                let normalized = zdirstat::util::path::normalize_input_path(root)?;
                crate::local_input::resolve_directory(&normalized)
            })
            .collect(),
        None => Ok(vec![crate::local_input::resolve_directory(
            &zdirstat::util::path::default_root(!user)?,
        )?]),
    }
}

fn index_matches_config(
    database: &std::path::Path,
    path: &std::path::Path,
) -> Result<bool, RunError> {
    let text = std::fs::read_to_string(path)?;
    let config: InstallConfig = toml_edit::de::from_str(&text)
        .map_err(|_| format!("invalid expected service config at {path:?}"))?;
    let mut expected = configured_install_roots(config.daemon.roots.as_deref(), false)?;
    let actual_roots = zdirstat::index::Index::open_existing_pinned(database)?
        .read()?
        .roots()?;
    let Ok(mut actual) = actual_roots
        .iter()
        .map(|root| crate::local_input::resolve_directory(root))
        .collect::<Result<Vec<_>, _>>()
    else {
        return Ok(false);
    };
    expected.sort();
    actual.sort();
    Ok(!expected.is_empty() && actual == expected)
}

fn migrate_index(options: &ArgMatches) -> RunResult {
    migrate_index_after_check(options, || Ok(()))
}

fn migrate_index_after_check(
    options: &ArgMatches,
    before_backup: impl FnOnce() -> RunResult,
) -> RunResult {
    use rusqlite::{
        Connection, OpenFlags,
        backup::{Backup, StepResult},
    };
    use zdirstat::api::WriterLease;
    use zdirstat::loading::{LoadingKind, LoadingTracker, TerminalLoading};

    let source = options.get_one::<PathBuf>("source-data").unwrap();
    let target = options.get_one::<PathBuf>("target-data").unwrap();
    if !source.is_absolute() || !target.is_absolute() {
        return Err("index migration requires absolute state directories".into());
    }
    if let Some(path) = options.get_one::<PathBuf>("source-config") {
        let text = std::fs::read_to_string(path)?;
        let config: InstallConfig = toml_edit::de::from_str(&text)
            .map_err(|_| format!("invalid existing service config at {path:?}"))?;
        if config.daemon.index_file.is_some() {
            return Err(
                "existing service uses a custom index_file; preserve it and migrate it explicitly"
                    .into(),
            );
        }
    }
    let database = source.join("index.sqlite3");
    let metadata = std::fs::symlink_metadata(&database)?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err("existing index must be a regular file".into());
    }
    std::fs::create_dir_all(target)?;
    if dunce::canonicalize(source)? == dunce::canonicalize(target)? {
        return Err("source and destination state directories are the same".into());
    }
    let destination = target.join("index.sqlite3");
    if destination.exists() {
        return Err(format!(
            "destination index {destination:?} already exists; neither index was changed"
        )
        .into());
    }
    let expected_config = options.get_one::<PathBuf>("expected-config");
    if let Some(path) = expected_config
        && !index_matches_config(&database, path)?
    {
        println!(
            "Existing profile index has different roots; it was retained and the system service will create its own index."
        );
        return Ok(());
    }
    let (_source_lease, database) = WriterLease::acquire_for_index(source, &database)?;
    let _target_lease = WriterLease::acquire(target)?;
    if destination.exists() {
        return Err(format!(
            "destination index {destination:?} already exists; neither index was changed"
        )
        .into());
    }
    if let Some(path) = expected_config
        && !index_matches_config(&database, path)?
    {
        println!(
            "Existing profile index has different roots; it was retained and the system service will create its own index."
        );
        return Ok(());
    }
    before_backup()?;
    let source_db = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let temporary = tempfile::Builder::new()
        .prefix(".index-migration-")
        .tempfile_in(target)?;
    let progress = std::sync::Arc::new(LoadingTracker::new(LoadingKind::IndexMigration));
    let animation = TerminalLoading::start(
        progress.clone(),
        true,
        zdirstat::util::terminal::supports_utf8(),
    );
    {
        let mut copy = Connection::open(temporary.path())?;
        {
            let backup = Backup::new(&source_db, &mut copy)?;
            let mut busy_since = None;
            loop {
                let state = backup.step(128)?;
                let pages = backup.progress();
                if let (Ok(total), Ok(remaining)) = (
                    u64::try_from(pages.pagecount),
                    u64::try_from(pages.remaining),
                ) {
                    progress.update(
                        LoadingKind::IndexMigration,
                        total.saturating_sub(remaining),
                        (total > 0).then_some(total),
                    );
                }
                match state {
                    StepResult::Done => break,
                    StepResult::More => {
                        busy_since = None;
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    StepResult::Busy | StepResult::Locked => {
                        let since = busy_since.get_or_insert_with(std::time::Instant::now);
                        if since.elapsed() >= std::time::Duration::from_secs(5) {
                            return Err("the source index remained busy during migration".into());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    _ => return Err("unexpected index migration state".into()),
                }
            }
        }
        let mode: String = copy.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err("could not finalize the copied index".into());
        }
    }
    zdirstat::index::Index::open_existing(temporary.path())?;
    if let Some(path) = expected_config
        && !index_matches_config(temporary.path(), path)?
    {
        progress.finish();
        drop(animation);
        println!(
            "Copied profile index no longer matches the system roots; the original was retained and the system service will create its own index."
        );
        return Ok(());
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&destination)
        .map_err(|error| error.error)?;
    progress.finish();
    drop(animation);
    println!(
        "Copied the existing index into {}; original retained.",
        target.display()
    );
    Ok(())
}

fn validate_install_config(options: &ArgMatches) -> RunResult {
    fn load(path: &std::path::Path) -> Result<InstallConfig, RunError> {
        let text = std::fs::read_to_string(path)?;
        toml_edit::de::from_str(&text)
            .map_err(|_| format!("invalid managed config at {path:?}").into())
    }
    let existing_path = options.get_one::<PathBuf>("existing").unwrap();
    crate::daemon_cli::validate_managed_config(existing_path)?;
    let existing = load(existing_path)?;
    let candidate = load(options.get_one::<PathBuf>("candidate").unwrap())?;
    let user = options
        .get_one::<String>("scope")
        .is_some_and(|scope| scope == "user");
    let roots = configured_install_roots(existing.daemon.roots.as_deref(), user)?;
    for root in &roots {
        if user && crate::local_input::is_filesystem_root(root)? {
            return Err(
                "A user service cannot index a filesystem root; use an elevated system service."
                    .into(),
            );
        }
        crate::local_input::check_scan_root(root)?;
    }
    if options.get_flag("check-root") {
        let requested = candidate
            .daemon
            .roots
            .as_deref()
            .and_then(|roots| roots.first())
            .ok_or("requested root is missing")?;
        if roots.len() != 1 || roots[0] != crate::local_input::resolve_directory(requested)? {
            return Err("Existing service roots differ from the explicitly requested root; update the configuration before reinstalling.".into());
        }
    }
    if options.get_flag("check-method") {
        let requested = candidate
            .daemon
            .ntfs_mft
            .ok_or("requested scan method is missing")?;
        if existing.daemon.ntfs_mft.unwrap_or(true) != requested {
            return Err("Existing service scan method differs from the explicitly requested method; update the configuration before reinstalling.".into());
        }
    }
    if options.get_flag("check-port") {
        let requested = candidate.api.port.ok_or("requested API port is missing")?;
        if existing.api.port.unwrap_or(zdirstat::api::DEFAULT_PORT) != requested {
            return Err("Existing service API port differs from the explicitly requested port; update the configuration before reinstalling.".into());
        }
    }
    Ok(())
}

pub fn run(matches: &ArgMatches) -> RunResult {
    let Some((verb, options)) = matches.subcommand() else {
        return crate::daemon_cli::run_service(matches);
    };
    if verb == "__validate-install-config" {
        return validate_install_config(options);
    }
    if verb == "__migrate-index" {
        return migrate_index(options);
    }
    if !matches!(verb, "install" | "start" | "stop" | "restart" | "uninstall") {
        return crate::daemon_cli::run(matches);
    }
    let scope = scope(options);
    let name = options
        .get_one::<String>("name")
        .expect("service name has a default");
    // Installing from the already-installed Unix executable replaces its
    // pathname. Resolve it before the installer unlinks the running image.
    let start_executable = if verb == "install" && *options.get_one::<bool>("start").unwrap() {
        Some(std::env::current_exe()?)
    } else {
        None
    };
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
        let root = match options.get_one::<PathBuf>("root") {
            Some(root) => root.clone(),
            None => zdirstat::util::path::default_root(scope == "system")?,
        };
        let root = crate::local_input::resolve_directory(&root)?;
        // User services run without elevation even when their installer is elevated.
        if scope == "user" && crate::local_input::is_filesystem_root(&root)? {
            return Err(
                "A user service cannot index a filesystem root; use an elevated system service."
                    .into(),
            );
        }
        crate::local_input::check_scan_root(&root)?;
        let clean_root = zdirstat::util::path::clean_path(&root);
        let root = clean_root
            .to_str()
            .ok_or("service root must be representable in TOML")?;
        let mut file = tempfile::NamedTempFile::new()?;
        let mut document = toml_edit::DocumentMut::new();
        let mut roots = toml_edit::Array::new();
        roots.push(root);
        document["daemon"]["roots"] = toml_edit::value(roots);
        if let Some(method) = options.get_one::<String>("scan-method") {
            document["daemon"]["ntfs_mft"] = toml_edit::value(method != "walk");
        }
        let port = options
            .get_one::<std::num::NonZeroU16>("port")
            .map_or(zdirstat::api::DEFAULT_PORT, |port| port.get());
        document["api"]["port"] = toml_edit::value(i64::from(port));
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
        child.arg("-Name").arg(name);
        if verb == "install" {
            child
                .arg("-Install")
                .arg(scope)
                .arg("-Binary")
                .arg(std::env::current_exe()?)
                .arg("-Config")
                .arg(&**config.as_ref().unwrap())
                .arg("-ValidateConfig");
            if options.get_one::<PathBuf>("root").is_some() {
                child.arg("-CheckRoot");
            }
            if options.get_one::<String>("scan-method").is_some() {
                child.arg("-CheckMethod");
            }
            if options.get_one::<std::num::NonZeroU16>("port").is_some() {
                child.arg("-CheckPort");
            }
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
                .arg(scope)
                .arg("-ControlBinary")
                .arg(std::env::current_exe()?);
        }
        child
    };
    #[cfg(not(windows))]
    let mut child = {
        let mut child = ProcessCommand::new("sh");
        child.arg(&*script);
        child.arg(format!("--name={name}"));
        if verb == "install" {
            child
                .arg(format!("--install={scope}"))
                .arg(path_option("--binary=", &std::env::current_exe()?))
                .arg(path_option("--config=", config.as_ref().unwrap()))
                .arg("--validate-config");
            if options.get_one::<PathBuf>("root").is_some() {
                child.arg("--check-root");
            }
            if options.get_one::<String>("scan-method").is_some() {
                child.arg("--check-method");
            }
            if options.get_one::<std::num::NonZeroU16>("port").is_some() {
                child.arg("--check-port");
            }
            if scope == "system" {
                child.arg("--run-as=root");
            }
        } else {
            child
                .arg(format!(
                    "--{}",
                    if verb == "uninstall" { "remove" } else { verb }
                ))
                .arg(format!("--scope={scope}"))
                .arg(path_option("--control-binary=", &std::env::current_exe()?));
        }
        child
    };
    let status = child.status()?;
    if !status.success() {
        return Err(format!("service {verb} failed ({status})").into());
    }
    if let Some(executable) = start_executable {
        // Invoke the same implementation so status and failure handling are identical.
        return execute_start(scope, name, &executable);
    }
    Ok(())
}

fn execute_start(scope: &str, name: &str, executable: &std::path::Path) -> Result<(), RunError> {
    let status = ProcessCommand::new(executable)
        .args([
            "service",
            "start",
            if scope == "user" {
                "--user"
            } else {
                "--system"
            },
        ])
        .args(["--name", name])
        .status()
        .map_err(|error| {
            format!(
                "service installed, but could not launch start using {}: {error}",
                executable.display()
            )
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("service installed, but start failed ({status})").into())
    }
}

#[cfg(test)]
mod scope_tests {
    use super::{command, execute_start, migrate_index, migrate_index_after_check, scope};

    #[test]
    fn install_start_launch_failure_reports_installed_state() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-zdirstat-executable");
        let error = execute_start("user", "fixture", &missing)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("service installed, but could not launch start"),
            "{error}"
        );
        assert!(error.contains("missing-zdirstat-executable"), "{error}");
    }

    #[test]
    fn profile_index_migration_requires_matching_roots_and_preserves_source() {
        use std::ops::ControlFlow;
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let target = temporary.path().join("target");
        let root = temporary.path().join("user-root");
        let other = temporary.path().join("system-root");
        for directory in [&source, &target, &root, &other] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::write(root.join("file"), b"data").unwrap();
        let database = source.join("index.sqlite3");
        let index = zdirstat::index::Index::open(&database).unwrap();
        let keeper = rusqlite::Connection::open(&database).unwrap();
        keeper.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; BEGIN; SELECT count(*) FROM sqlite_master;").unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        drop(index);
        assert!(
            std::fs::metadata(source.join("index.sqlite3-wal"))
                .unwrap()
                .len()
                > 32
        );
        let config = temporary.path().join("config.toml");
        let write_config = |path: &std::path::Path| {
            let mut doc = toml_edit::DocumentMut::new();
            let mut roots = toml_edit::Array::new();
            roots.push(path.to_str().unwrap());
            doc["daemon"]["roots"] = toml_edit::value(roots);
            std::fs::write(&config, doc.to_string()).unwrap();
        };
        let options = || {
            command()
                .try_get_matches_from([
                    std::ffi::OsString::from("service"),
                    "__migrate-index".into(),
                    "--source-data".into(),
                    source.clone().into_os_string(),
                    "--target-data".into(),
                    target.clone().into_os_string(),
                    "--expected-config".into(),
                    config.clone().into_os_string(),
                ])
                .unwrap()
        };
        write_config(&other);
        let lease = zdirstat::api::WriterLease::acquire_for_index(&source, &database).unwrap();
        let matches = options();
        migrate_index(matches.subcommand().unwrap().1).unwrap();
        assert!(!target.join("index.sqlite3").exists());
        assert!(database.exists());
        write_config(&root);
        let matches = options();
        assert!(migrate_index(matches.subcommand().unwrap().1).is_err());
        drop(lease);
        let matches = options();
        migrate_index_after_check(matches.subcommand().unwrap().1, || {
            write_config(&other);
            Ok(())
        })
        .unwrap();
        assert!(!target.join("index.sqlite3").exists());
        assert!(database.exists());
        write_config(&root);
        let matches = options();
        migrate_index_after_check(matches.subcommand().unwrap().1, || {
            // Simulate a noncooperating writer changing the source after the
            // application-level lease and root check were acquired.
            let changed = zdirstat::index::Index::open(&database)?;
            let update = changed.scan(&other, |_| ControlFlow::Continue(()))?;
            changed.commit_revision(&[update])?;
            Ok(())
        })
        .unwrap();
        assert!(!target.join("index.sqlite3").exists());
        assert!(database.exists());
        let mut doc = toml_edit::DocumentMut::new();
        let mut roots = toml_edit::Array::new();
        roots.push(root.to_str().unwrap());
        roots.push(other.to_str().unwrap());
        doc["daemon"]["roots"] = toml_edit::value(roots);
        std::fs::write(&config, doc.to_string()).unwrap();
        let matches = options();
        migrate_index(matches.subcommand().unwrap().1).unwrap();
        assert!(database.exists());
        let copied = zdirstat::index::Index::open_existing(target.join("index.sqlite3")).unwrap();
        assert!(
            copied
                .read()
                .unwrap()
                .by_path(&root, &root.join("file"))
                .unwrap()
                .is_some()
        );
        assert_eq!(copied.read().unwrap().roots().unwrap().len(), 2);
        drop(copied);
        keeper.execute_batch("ROLLBACK").unwrap();
        drop(keeper);
    }

    #[test]
    fn service_scope_and_install_start_defaults_are_consistent() {
        for (flags, expected) in [
            (vec![], "system"),
            (vec!["--user"], "user"),
            (vec!["--user=false"], "system"),
            (vec!["--system"], "system"),
            (vec!["--system=false"], "user"),
        ] {
            let mut args = vec!["service", "install"];
            args.extend(flags);
            let matches = command().try_get_matches_from(args).unwrap();
            let (_, install) = matches.subcommand().unwrap();
            assert_eq!(scope(install), expected);
            assert_eq!(install.get_one::<bool>("start"), Some(&true));
        }
        let matches = command()
            .try_get_matches_from(["service", "install", "--start=false"])
            .unwrap();
        assert_eq!(
            matches.subcommand().unwrap().1.get_one::<bool>("start"),
            Some(&false)
        );
        assert!(
            command()
                .try_get_matches_from(["service", "install", "--user", "--system"])
                .is_err()
        );
        for verb in ["start", "stop", "restart", "uninstall"] {
            for (flag, expected) in [
                (None, "system"),
                (Some("--user"), "user"),
                (Some("--system"), "system"),
            ] {
                let mut args = vec!["service", verb];
                args.extend(flag);
                let matches = command().try_get_matches_from(args).unwrap();
                assert_eq!(scope(matches.subcommand().unwrap().1), expected);
            }
            assert!(
                command()
                    .try_get_matches_from(["service", verb, "--user", "--system"])
                    .is_err()
            );
        }
    }

    #[test]
    fn install_config_roots_clean_verbatim_and_default_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let cleaned = zdirstat::util::path::clean_path(&canonical);
        #[cfg(windows)]
        assert!(!cleaned.to_string_lossy().starts_with(r"\\?\"));
        let resolved =
            super::configured_install_roots(Some(&[cleaned.into_owned()]), true).unwrap();
        assert_eq!(resolved, vec![canonical]);
        let defaulted = super::configured_install_roots(None, true).unwrap();
        assert_eq!(defaulted.len(), 1);
    }
}
