use std::{
    env, fs, io,
    net::{Ipv4Addr, Ipv6Addr},
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use clap_builder::{Arg, ArgAction, ArgMatches, Command, builder::PathBufValueParser};
use serde::Deserialize;
use zdirstat::{
    api::{
        self, Api, Client, ListenerConfig, Refresh, RefreshPhase, RefreshReply, TlsFiles,
        TlsPassword, WriterLease,
    },
    daemon::{
        RefreshHandle, RefreshRequest, Runtime, Settings,
        service::{self, Control, RunError, RunResult, Shutdown},
    },
    index::Index,
    util::env::Environment,
};

fn path_arg(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_parser(PathBufValueParser::new())
        .help(help)
}

pub fn command() -> Command {
    Command::new("daemon")
        .about("Run the managed filesystem index and its API")
        .arg(crate::ntfs_flag(false))
        .arg(
            Arg::new("fast-initial-scan")
                .long("fast-initial-scan")
                .action(ArgAction::SetTrue)
                .help("Do not limit disk activity during the first complete service scan"),
        )
        .arg(path_arg("config", "Managed TOML file"))
        .arg(path_arg("log-dir", "Directory for per-process service logs").hide(true))
        .arg(Arg::new("config-sha256").long("config-sha256").hide(true))
        .arg(path_arg(
            "data-dir",
            "Private directory for this instance's index and control records",
        ))
        .arg(
            Arg::new("service-scope")
                .long("service-scope")
                .value_parser(["user", "system"])
                .default_value("user"),
        )
        .arg(
            Arg::new("service-manager")
                .long("service-manager")
                .value_parser(["systemd", "launchctl", "windows"]),
        )
        .arg(
            Arg::new("service-name")
                .long("service-name")
                .default_value("zdirstat"),
        )
        .subcommand(
            Command::new("probe")
                .hide(true)
                .arg(path_arg("config", "").required(true))
                .arg(path_arg("data-dir", "").required(true)),
        )
        .subcommand(
            Command::new("stopped")
                .hide(true)
                .arg(path_arg("data-dir", "").required(true)),
        )
        .subcommand(
            Command::new("request-stop")
                .hide(true)
                .arg(path_arg("data-dir", "").required(true)),
        )
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FileConfig {
    daemon: RefreshConfig,
    api: ApiConfig,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RefreshConfig {
    roots: Vec<PathBuf>,
    index_file: Option<PathBuf>,
    ntfs_mft: Option<bool>,
    fast_initial_scan: Option<bool>,
    reconcile_seconds: Option<NonZeroU32>,
    observations_per_second: Option<NonZeroU32>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ApiConfig {
    address: Option<Ipv4Addr>,
    address6: Option<Ipv6Addr>,
    port: Option<NonZeroU16>,
    endpoint: Option<String>,
    ca_file: Option<PathBuf>,
    token_file: Option<PathBuf>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    tls_key_password_file: Option<PathBuf>,
}

impl FileConfig {
    fn read(path: &Path) -> Result<Self, RunError> {
        Self::read_checked(path, None)
    }

    fn read_checked(path: &Path, expected_hash: Option<&str>) -> Result<Self, RunError> {
        let contents = fs::read_to_string(path).map_err(|error| {
            format!("could not read managed config {path:?}: {error}. Install the selected service scope or provide --config")
        })?;
        if let Some(expected) = expected_hash {
            use sha2::Digest;
            let actual = hex::encode(sha2::Sha256::digest(contents.as_bytes()));
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!("managed config {path:?} changed after system service installation; reinstall from an elevated terminal to approve it").into());
            }
        }
        let mut config: Self = toml_edit::de::from_str(&contents).map_err(|error| {
            let line = error.span().map_or(1, |span| contents[..span.start].bytes().filter(|byte| *byte == b'\n').count() + 1);
            // TOML parse and value errors may quote the original setting.
            format!("invalid managed TOML at {path:?} line {line}. Check field names and types in docs/service.md")
        })?;
        let directory = path.parent().expect("absolute TOML file has a parent");
        for value in [
            &mut config.daemon.index_file,
            &mut config.api.ca_file,
            &mut config.api.token_file,
            &mut config.api.tls_cert,
            &mut config.api.tls_key,
            &mut config.api.tls_key_password_file,
        ]
        .into_iter()
        .flatten()
        {
            if value.is_relative() {
                *value = directory.join(&*value);
            }
        }
        Ok(config)
    }

    fn refresh_settings(&self, path: &Path, data_dir: &Path) -> Result<Settings, RunError> {
        let defaults = Settings::default();
        let dotenv = path.with_file_name(".env");
        let environment = Environment::capture()
            .with_dotenv(&dotenv)
            .map_err(|error| format!("managed environment file {dotenv:?}: {error}"))?;
        let name = "ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND";
        let rate = if let Some(value) = environment.process(name) {
            Some(
                value
                    .to_str()
                    .and_then(|value| value.trim().parse().ok())
                    .ok_or_else(|| {
                        format!("{name} in the process environment must be a positive integer")
                    })?,
            )
        } else if let Some((value, source)) = environment.dotenv(name) {
            Some(
                value
                    .trim()
                    .parse()
                    .map_err(|_| format!("{name} in {source:?} must be a positive integer"))?,
            )
        } else {
            None
        };
        Ok(Settings {
            roots: self.daemon.roots.clone(),
            ntfs_mft: self.daemon.ntfs_mft.unwrap_or(defaults.ntfs_mft),
            state_directory: Some(dunce::canonicalize(data_dir)?),
            index_file: None,
            reconcile_interval: self
                .daemon
                .reconcile_seconds
                .map_or(defaults.reconcile_interval, |seconds| {
                    Duration::from_secs(u64::from(seconds.get()))
                }),
            observations_per_second: rate
                .or(self.daemon.observations_per_second)
                .unwrap_or(defaults.observations_per_second),
            managed_service: false,
            fast_initial_scan: self.daemon.fast_initial_scan.unwrap_or(false),
        })
    }
}

impl ApiConfig {
    fn listener(&self) -> Result<ListenerConfig, RunError> {
        let tls = match (&self.tls_cert, &self.tls_key, &self.tls_key_password_file) {
            (Some(cert), Some(key), password) => Some(TlsFiles {
                cert: cert.clone(),
                key: key.clone(),
                password: password.clone().map(TlsPassword::File),
            }),
            (None, None, None) => None,
            _ => return Err("api.tls_cert and api.tls_key are required together for TLS".into()),
        };
        Ok(ListenerConfig {
            ipv4: self.address,
            ipv6: self.address6,
            port: self.port.map_or(api::DEFAULT_PORT, NonZeroU16::get),
            tls,
            token_file: self.token_file.clone(),
        })
    }

    fn endpoint(&self) -> String {
        self.endpoint.clone().unwrap_or_else(|| {
            let scheme = if self.tls_cert.is_some() {
                "https"
            } else {
                "http"
            };
            let address = self
                .address
                .filter(|address| !address.is_unspecified())
                .unwrap_or(Ipv4Addr::LOCALHOST);
            format!(
                "{scheme}://{address}:{}",
                self.port.map_or(api::DEFAULT_PORT, NonZeroU16::get)
            )
        })
    }

    fn client(&self) -> Result<Client, RunError> {
        Ok(Client::new(
            &self.endpoint(),
            self.token_file.as_deref(),
            self.ca_file.as_deref(),
        )?)
    }
}

pub(super) struct ManagedRefresh(pub(super) RefreshHandle);

impl Refresh for ManagedRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        self.0.roots()
    }

    fn request(&self, root: &Path) -> RefreshReply {
        match self.0.request_refresh(root) {
            RefreshRequest::Queued => RefreshReply::Queued,
            RefreshRequest::AlreadyPending => RefreshReply::AlreadyPending,
            RefreshRequest::Fresh => RefreshReply::Fresh,
            RefreshRequest::UnknownRoot | RefreshRequest::Stopping => RefreshReply::Busy,
        }
    }

    fn force(&self, root: &Path, completion: api::ReconcileCompletion) -> Option<u64> {
        self.0.force_refresh(root, completion)
    }

    fn reconcile_path(
        &self,
        root: &Path,
        path: &Path,
        completion: api::ReconcileCompletion,
    ) -> bool {
        self.0.reconcile_path_after_mutation(root, path, completion)
    }

    fn reconcile(&self, root: &Path, completion: api::ReconcileCompletion) -> bool {
        self.0.reconcile_after_mutation(root, completion)
    }
}

const PLATFORM: &str = if cfg!(windows) {
    "windows"
} else if cfg!(target_os = "macos") {
    "launchctl"
} else {
    "systemd"
};

fn absolute(path: PathBuf, label: &str) -> Result<PathBuf, RunError> {
    if !path.is_absolute() {
        return Err(format!("{label} requires an absolute path, got {path:?}").into());
    }
    Ok(path)
}

fn home() -> Result<PathBuf, RunError> {
    env::home_dir().ok_or_else(|| {
        "cannot resolve the current user's home; supply --config and --data-dir".into()
    })
}

pub(super) fn defaults(system: bool, config: bool) -> Result<PathBuf, RunError> {
    if cfg!(windows) {
        if system {
            let base = PathBuf::from(
                env::var_os("PROGRAMDATA").unwrap_or_else(|| r"C:\ProgramData".into()),
            )
            .join("zdirstat/service/zdirstat");
            return Ok(base.join(if config { "config" } else { "state" }));
        }
        if config {
            let appdata = PathBuf::from(env::var_os("APPDATA").ok_or("APPDATA is unavailable")?)
                .join("zdirstat");
            let profile = home()?;
            let candidates = [
                appdata,
                profile.join(".config/zdirstat"),
                profile.join(".zdirstat"),
            ];
            return Ok(candidates
                .iter()
                .find(|path| path.join("config.toml").is_file())
                .unwrap_or(&candidates[0])
                .clone());
        }
        let directory =
            PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?);
        return Ok(directory.join("zdirstat/service/user/zdirstat/state"));
    }
    if cfg!(target_os = "macos") {
        let directory = if system {
            PathBuf::from("/Library/Application Support/zdirstat/system")
        } else {
            home()?.join("Library/Application Support/zdirstat")
        };
        return Ok(directory
            .join("zdirstat")
            .join(if config { "config" } else { "state" }));
    }
    let directory = if system {
        PathBuf::from(if config { "/etc" } else { "/var/lib" })
    } else if let Some(directory) = env::var_os(if config {
        "XDG_CONFIG_HOME"
    } else {
        "XDG_STATE_HOME"
    })
    .filter(|value| !value.is_empty())
    {
        PathBuf::from(directory)
    } else {
        home()?.join(if config { ".config" } else { ".local/state" })
    };
    Ok(directory.join("zdirstat/zdirstat"))
}

fn asynchronous() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn shared_application_root(data_dir: &Path, log_dir: &Path) -> Option<PathBuf> {
    let root = log_dir
        .parent()
        .filter(|root| root.file_name().is_some_and(|name| name == "zdirstat"))?;
    let root = dunce::canonicalize(root).ok()?;
    let state = dunce::canonicalize(data_dir).ok()?;
    state.starts_with(&root).then_some(root)
}

async fn serve(
    shutdown: Shutdown,
    config_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    label: &str,
    config_hash: Option<&str>,
    scan_mode: (Option<bool>, bool, bool),
) -> RunResult {
    let (ntfs_mft, managed_service, fast_initial_scan) = scan_mode;
    let config = FileConfig::read_checked(config_path, config_hash)?;
    let mut settings = config.refresh_settings(config_path, data_dir)?;
    settings.managed_service = managed_service;
    settings.fast_initial_scan |= fast_initial_scan;
    // Do not schedule a scan every time our own CPU sampler writes a log.
    // Only broaden the excluded state directory to a dedicated zdirstat root,
    // and only when both state and logs are actually inside that root.
    if let Some(root) = shared_application_root(data_dir, log_dir) {
        settings.state_directory = Some(root);
    }
    if let Some(ntfs_mft) = ntfs_mft {
        settings.ntfs_mft = ntfs_mft;
    }
    let listener = config.api.listener()?;
    // Validate the endpoint and client trust options before claiming readiness.
    config.api.client()?;
    let requested_database = config
        .daemon
        .index_file
        .clone()
        .unwrap_or_else(|| data_dir.join("index.sqlite3"));
    let (lease, database) = WriterLease::acquire_for_index(data_dir, &requested_database)?;
    settings.index_file = Some(database.clone());
    let index = Index::open(database)?;
    let mut control = Control::create(data_dir)?;
    let refresh = RefreshHandle::new(settings.roots.clone())?;
    let api = Api::new(index.clone(), Arc::new(ManagedRefresh(refresh.clone())))?;
    for root in refresh.roots() {
        api.progress(api::Progress {
            root,
            phase: RefreshPhase::Queued,
            observed: 0,
            issues: 0,
            message: None,
        });
    }
    let bound = listener.bind(api.clone()).await.map_err(|error| {
        format!("{label}: {error}. If the other scope owns this port, change [api].port in {config_path:?}")
    })?;
    let commit_api = api.clone();
    let preview_api = api.clone();
    let runtime = Runtime::start_with_preview(
        index,
        settings,
        refresh,
        move |commits| Ok(commit_api.publish(commits)?),
        move |progress| {
            let phase = if progress.committing {
                RefreshPhase::Committing
            } else if progress.active {
                RefreshPhase::Scanning
            } else if progress.error.is_some() {
                RefreshPhase::Failed
            } else {
                RefreshPhase::Complete
            };
            api.progress(api::Progress {
                root: progress.root,
                phase,
                observed: progress.observed,
                issues: progress.issues,
                message: progress.error,
            });
        },
        move |preview| preview_api.preview(preview),
    )?;
    let endpoint = config.api.endpoint();
    control.mark_ready(endpoint.clone())?;
    shutdown.running()?;
    eprintln!(
        "zdirstat {label} ready at {endpoint}; listening on {:?}",
        bound.addresses()
    );
    let result = bound.serve(shutdown.wait(&control)).await;
    drop(runtime);
    drop(control);
    drop(lease);
    Ok(result?)
}

fn control(matches: &ArgMatches, verb: &str) -> RunResult {
    let data = absolute(
        matches
            .get_one::<PathBuf>("data-dir")
            .unwrap()
            .to_path_buf(),
        "--data-dir",
    )?;
    if verb == "stopped" {
        WriterLease::acquire(&data)?;
        return Ok(());
    }
    if verb == "request-stop" {
        return Ok(service::request_stop(&data)?);
    }
    let file = absolute(
        matches.get_one::<PathBuf>("config").unwrap().to_path_buf(),
        "--config",
    )?;
    let instance = service::instance(&data)?;
    let config = FileConfig::read(&file)?;
    let endpoint = config.api.endpoint();
    if instance.endpoint.as_deref() != Some(endpoint.as_str()) {
        return Err("waiting for this instance to bind the configured endpoint".into());
    }
    let client = config.api.client()?;
    let status = asynchronous()?.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), client.status()).await
    })??;
    if status.pid != instance.pid {
        return Err(format!(
            "endpoint {endpoint} belongs to PID {}, expected instance PID {}",
            status.pid, instance.pid
        )
        .into());
    }
    println!(
        "State ready | PID {} | API {endpoint} | revision {}",
        status.pid, status.watermark.0
    );
    Ok(())
}

pub fn run(matches: &ArgMatches) -> RunResult {
    if let Some((verb, subcommand)) = matches.subcommand() {
        return control(subcommand, verb);
    }
    let scope = matches.get_one::<String>("service-scope").unwrap();
    let manager = matches
        .get_one::<String>("service-manager")
        .map_or(PLATFORM, String::as_str);
    if manager != PLATFORM {
        return Err(format!("service manager {manager} is unavailable on this platform").into());
    }
    let system = scope == "system";
    let path = |argument, config| {
        let path = matches.get_one::<PathBuf>(argument).map_or_else(
            || {
                defaults(system, config).map(|path| {
                    if config {
                        path.join("config.toml")
                    } else {
                        path
                    }
                })
            },
            |path| Ok(path.clone()),
        )?;
        absolute(path, argument)
    };
    let config = path("config", true)?;
    let data = path("data-dir", false)?;
    let log_dir = if cfg!(windows) && system {
        PathBuf::from(env::var_os("PROGRAMDATA").unwrap_or_else(|| r"C:\ProgramData".into()))
            .join("zdirstat")
            .join("logs")
    } else {
        matches
            .get_one::<PathBuf>("log-dir")
            .cloned()
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default())
                        .join("zdirstat/logs")
                } else {
                    data.join("logs")
                }
            })
    };
    let log_dir = absolute(log_dir, "log-dir")?;
    let config_hash = matches.get_one::<String>("config-sha256").cloned();
    let name = matches.get_one::<String>("service-name").unwrap();
    let label = format!("{manager} {scope} instance {name}");
    let scm_name = (manager == "windows" && system).then(|| name.clone());
    let parent = zdirstat::telemetry::Context::current();
    let ntfs_mft = matches.get_one::<String>("scan-method").map(|v| v == "mft");
    let fast_initial_scan = matches.get_flag("fast-initial-scan");
    let explicit_manager = matches.value_source("service-manager")
        == Some(clap_builder::parser::ValueSource::CommandLine);
    let manager = manager.to_owned();
    let scope = scope.to_owned();
    let name = name.clone();
    service::supervise(scm_name, move |shutdown| {
        let _parent = parent.attach();
        let managed = shutdown.is_managed(&manager, &name, &scope, explicit_manager);
        let _log = service::redirect_logs(&log_dir)?;
        #[cfg(windows)]
        let _cpu_limit = if managed {
            let limit = service::limit_cpu()?;
            eprintln!(
                "managed service CPU limit: 5% of total processor capacity; below-normal priority"
            );
            Some(limit)
        } else {
            None
        };
        #[cfg(windows)]
        if system {
            service::validate_privileged_directory(&data)?;
            let config_dir = config
                .parent()
                .ok_or("system configuration has no directory")?;
            service::validate_privileged_directory(config_dir)?;
        }
        fs::create_dir_all(&data)?;
        env::set_current_dir(&data)?;
        let result = asynchronous()?.block_on(serve(
            shutdown,
            &config,
            &data,
            &log_dir,
            &label,
            config_hash.as_deref(),
            (ntfs_mft, managed, fast_initial_scan),
        ));
        if let Err(error) = &result {
            eprintln!("zdirstat {label} failed: {error}");
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::FileConfig;
    use sha2::{Digest, Sha256};

    #[test]
    fn log_and_state_share_only_the_dedicated_application_root() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("zdirstat");
        let data = app.join("service/zdirstat/state");
        let logs = app.join("logs");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        assert_eq!(
            super::shared_application_root(&data, &logs),
            Some(dunce::canonicalize(&app).unwrap())
        );
        assert_eq!(super::shared_application_root(temp.path(), &logs), None);
        let outside = temp.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(super::shared_application_root(&data, &outside), None);
    }

    #[test]
    fn system_config_hash_is_checked_against_the_bytes_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[daemon]\nroots = []\n";
        std::fs::write(&path, original).unwrap();
        let expected = hex::encode(Sha256::digest(original.as_bytes()));
        assert!(FileConfig::read_checked(&path, Some(&expected)).is_ok());
        std::fs::write(&path, "[daemon]\nroots = ['/']\n").unwrap();
        assert!(FileConfig::read_checked(&path, Some(&expected)).is_err());
    }

    #[test]
    fn index_file_is_resolved_from_managed_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[daemon]\nindex_file = 'indexes/custom.sqlite3'\n").unwrap();
        let config = FileConfig::read(&path).unwrap();
        assert_eq!(
            config.daemon.index_file.unwrap(),
            dir.path().join("indexes/custom.sqlite3")
        );
    }
}
