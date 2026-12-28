use std::{
    env, fs, io,
    net::{Ipv4Addr, Ipv6Addr},
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use clap_builder::{Arg, ArgMatches, Command, builder::PathBufValueParser};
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

pub(crate) fn database_size_max_arg() -> Arg {
    Arg::new("database-size-max")
        .long("database-size-max")
        .value_name("SIZE")
        .value_parser(zdirstat::index::parse_byte_size)
        .help(
            "Maximum SQLite index database size before halting indexing (e.g. '4 GiB', '2.8 MiB') [default: 8 GiB]",
        )
}

pub fn command() -> Command {
    Command::new("daemon")
        .about("Run the managed filesystem index and its API")
        .arg(crate::ntfs_flag(false))
        .arg(database_size_max_arg())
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
    roots: Option<Vec<PathBuf>>,
    index_file: Option<PathBuf>,
    ntfs_mft: Option<bool>,
    reconcile_seconds: Option<NonZeroU32>,
    observations_per_second: Option<NonZeroU32>,
    database_size_max: Option<String>,
}

impl RefreshConfig {
    fn resolved_roots(&self) -> Result<Vec<PathBuf>, RunError> {
        match &self.roots {
            Some(roots) => Ok(roots.clone()),
            None => Ok(vec![crate::index_cli::default_root()?]),
        }
    }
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
        if let Some(roots) = &mut config.daemon.roots {
            for root in roots.iter_mut() {
                *root = zdirstat::util::path::normalize_input_path(root)?;
            }
        }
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
            *value = zdirstat::util::path::normalize_input_path(value)?;
            if value.is_relative() {
                *value = directory.join(&*value);
            }
        }
        Ok(config)
    }

    fn read_or_default(
        path: &Path,
        expected_hash: Option<&str>,
        allow_default: bool,
    ) -> Result<Self, RunError> {
        if allow_default && expected_hash.is_none() {
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut config = Self::default();
                    config.daemon.roots = Some(vec![crate::index_cli::default_root()?]);
                    return Ok(config);
                }
                _ => {}
            }
        }
        Self::read_checked(path, expected_hash)
    }

    fn refresh_settings(&self, path: &Path, data_dir: &Path) -> Result<Settings, RunError> {
        let defaults = Settings::default();
        let env_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let environment = Environment::capture()
            .with_dotenv_dir(env_dir)
            .map_err(|(file, error)| format!("managed environment file {file:?}: {error}"))?;
        let rate = observation_rate(&environment)?;
        let database_size_max = Some(resolve_database_size_max(
            &environment,
            None,
            self.daemon.database_size_max.as_deref(),
        )?);
        Ok(Settings {
            roots: self.daemon.resolved_roots()?,
            ntfs_mft: self.daemon.ntfs_mft.unwrap_or(defaults.ntfs_mft),
            state_directory: Some(dunce::canonicalize(data_dir)?),
            index_file: None,
            database_size_max,
            reconcile_interval: self
                .daemon
                .reconcile_seconds
                .map_or(defaults.reconcile_interval, |seconds| {
                    Duration::from_secs(u64::from(seconds.get()))
                }),
            observations_per_second: rate
                .or(self.daemon.observations_per_second)
                .unwrap_or(defaults.observations_per_second),
            estimate_initial_walk_rate: rate.is_none()
                && self.daemon.observations_per_second.is_none(),
            resumable_initial_walk: true,
        })
    }
}

fn observation_rate(environment: &Environment) -> Result<Option<NonZeroU32>, RunError> {
    let name = "ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND";
    if let Some(value) = environment.process(name) {
        Ok(Some(
            value
                .to_str()
                .and_then(|value| value.trim().parse().ok())
                .ok_or_else(|| {
                    format!("{name} in the process environment must be a positive integer")
                })?,
        ))
    } else if let Some((value, source)) = environment.dotenv(name) {
        Ok(Some(value.trim().parse().map_err(|_| {
            format!("{name} in {source:?} must be a positive integer")
        })?))
    } else {
        Ok(None)
    }
}

pub(super) fn foreground_observation_rate() -> Result<Option<NonZeroU32>, RunError> {
    let cwd = std::env::current_dir()?;
    let environment = Environment::capture()
        .with_dotenv_dir(&cwd)
        .map_err(|(file, error)| format!("foreground environment file {file:?}: {error}"))?;
    observation_rate(&environment)
}

pub(crate) fn resolve_database_size_max(
    environment: &Environment,
    cli_limit: Option<u64>,
    toml_limit: Option<&str>,
) -> Result<u64, RunError> {
    if let Some(limit) = cli_limit {
        return Ok(limit);
    }
    let name = "ZDIRSTAT_DATABASE_SIZE_MAX";
    if let Some(value) = environment.process(name) {
        let text = value
            .to_str()
            .ok_or_else(|| format!("{name} in the process environment is not valid UTF-8"))?;
        return zdirstat::index::parse_byte_size(text)
            .map_err(|error| format!("{name} in the process environment: {error}").into());
    }
    if let Some((value, source)) = environment.dotenv(name) {
        return zdirstat::index::parse_byte_size(value)
            .map_err(|error| format!("{name} in {source:?}: {error}").into());
    }
    if let Some(value) = toml_limit {
        return zdirstat::index::parse_byte_size(value)
            .map_err(|error| format!("daemon.database_size_max in config: {error}").into());
    }
    Ok(zdirstat::index::DEFAULT_DATABASE_SIZE_MAX)
}

pub(super) fn foreground_database_size_max(cli_limit: Option<u64>) -> Result<u64, RunError> {
    let cwd = std::env::current_dir()?;
    let environment = Environment::capture()
        .with_dotenv_dir(&cwd)
        .map_err(|(file, error)| format!("foreground environment file {file:?}: {error}"))?;
    resolve_database_size_max(&environment, cli_limit, None)
}

pub(super) fn validate_managed_config(path: &Path) -> RunResult {
    FileConfig::read(path).map(|_| ())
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

    fn scope_sync(&self, root: &Path, scope: &Path) -> Option<api::SnapshotSync> {
        let state = self.0.scope_sync_state(root, scope)?;
        Some(api::SnapshotSync {
            fresh: state.fresh,
            watched: state.watched,
            dirty_paths: state.dirty_paths,
            incomplete_dirs: Vec::new(),
        })
    }

    fn ingest(
        &self,
        kind: zdirstat::daemon::ClientIngestKind,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<zdirstat::daemon::ClientIngestReport, String>>>
    {
        self.0.ingest_client_update(kind).ok()
    }
}

/// Advertise configured roots while walk roots are admitted independently
/// after backend classification. Direct roots do not accept index mutations.
pub(super) struct ClassifiedRefresh {
    pub(super) roots: Vec<PathBuf>,
    pub(super) walk: ManagedRefresh,
}

impl ClassifiedRefresh {
    fn walk_root(&self, root: &Path) -> Option<PathBuf> {
        if !self.roots.iter().any(|configured| configured == root) {
            return None;
        }
        let roots = self.walk.0.roots();
        if let Some(exact) = roots.iter().find(|candidate| candidate.as_path() == root) {
            return Some(exact.clone());
        }
        let mut equivalent = roots
            .into_iter()
            .filter(|candidate| dunce::simplified(candidate) == dunce::simplified(root));
        let found = equivalent.next()?;
        equivalent.next().is_none().then_some(found)
    }
}

impl Refresh for ClassifiedRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }
    fn request(&self, root: &Path) -> RefreshReply {
        self.walk_root(root)
            .map_or(RefreshReply::Busy, |root| self.walk.request(&root))
    }
    fn force(&self, root: &Path, completion: api::ReconcileCompletion) -> Option<u64> {
        self.walk.force(&self.walk_root(root)?, completion)
    }
    fn reconcile_path(
        &self,
        root: &Path,
        path: &Path,
        completion: api::ReconcileCompletion,
    ) -> bool {
        let Some(walk_root) = self.walk_root(root) else {
            return false;
        };
        let Ok(relative) = dunce::simplified(path).strip_prefix(dunce::simplified(root)) else {
            return false;
        };
        if relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return false;
        }
        self.walk
            .reconcile_path(&walk_root, &walk_root.join(relative), completion)
    }
    fn reconcile(&self, root: &Path, completion: api::ReconcileCompletion) -> bool {
        self.walk_root(root)
            .is_some_and(|root| self.walk.reconcile(&root, completion))
    }
    fn scope_sync(&self, root: &Path, scope: &Path) -> Option<api::SnapshotSync> {
        let walk_root = self.walk_root(root)?;
        let mapped_scope = if dunce::simplified(scope) == dunce::simplified(root) {
            walk_root.clone()
        } else {
            let relative = dunce::simplified(scope)
                .strip_prefix(dunce::simplified(root))
                .ok()?;
            if relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return None;
            }
            walk_root.join(relative)
        };
        self.walk.scope_sync(&walk_root, &mapped_scope)
    }

    fn ingest(
        &self,
        kind: zdirstat::daemon::ClientIngestKind,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<zdirstat::daemon::ClientIngestReport, String>>>
    {
        self.walk.ingest(kind)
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
        let directory = if system {
            PathBuf::from(env::var_os("WINDIR").ok_or("WINDIR is unavailable")?)
                .join("System32/config/systemprofile/AppData/Local")
        } else {
            PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?)
        };
        return Ok(if system {
            directory.join("zdirstat")
        } else {
            crate::index_cli::windows_user_data_dir(&directory)?
        });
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

/// Two canonical paths overlap if one is an ancestor of the other on the same
/// filesystem volume. On Unix, distinct mounted volumes (such as `/` and a
/// mounted NTFS partition at `/mnt/windows`) do not overlap because traversal
/// stays within the root's own volume.
fn paths_overlap(a: &Path, b: &Path) -> bool {
    if !(a.starts_with(b) || b.starts_with(a)) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a_meta), Ok(b_meta)) = (fs::metadata(a), fs::metadata(b))
            && a_meta.dev() != b_meta.dev()
        {
            return false;
        }
    }
    true
}

/// Select only a disjoint root or one uniquely matching indexed root. An
/// unresolved alias or overlapping indexed scope must stay on the walk path.
pub(super) fn legacy_direct_candidate(root: &Path, indexed: &[PathBuf]) -> Option<Option<PathBuf>> {
    let root = dunce::canonicalize(root).ok()?;
    let mut exact = None;
    for existing in indexed {
        let resolved = dunce::canonicalize(existing).ok()?;
        if resolved == root {
            if exact.replace(existing.clone()).is_some() {
                return None;
            }
        } else if paths_overlap(&root, &resolved) {
            return None;
        }
    }
    Some(exact)
}

/// Direct sources must also be disjoint from every configured root, including
/// roots that do not yet have a committed database entry. Resolve aliases
/// before comparing, and fall back to walk if an overlap cannot be ruled out.
pub(super) fn direct_candidate(
    root: &Path,
    indexed: &[PathBuf],
    configured: &[PathBuf],
) -> Option<Option<PathBuf>> {
    let resolved_root = dunce::canonicalize(root).ok()?;
    let mut skipped_self = false;
    for other in configured {
        if other == root && !skipped_self {
            skipped_self = true;
            continue;
        }
        let resolved = dunce::canonicalize(other).ok()?;
        if paths_overlap(&resolved_root, &resolved) {
            return None;
        }
    }
    legacy_direct_candidate(root, indexed)
}

/// Allow transient direct-source failures to recover, but don't leave a root
/// unavailable forever if its raw device or permissions remain unavailable.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct DirectRecovery {
    since: Option<Instant>,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl DirectRecovery {
    fn failed(&mut self, now: Instant, limit: Duration) -> bool {
        now.saturating_duration_since(*self.since.get_or_insert(now)) >= limit
    }

    fn ready(&mut self) {
        self.since = None;
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn drain_direct_for_fallback(
    supervisor: api::direct::supervisor::DirectSupervisor,
    root: &Path,
    api: &Api,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    token: Option<&api::ManagedBackendToken>,
    message: String,
) -> Option<String> {
    match supervisor.shutdown_for_fallback(stop).await {
        Ok(()) => Some(message),
        Err(error) => {
            if !*stop.borrow() {
                let progress = api::Progress {
                    root: root.to_owned(),
                    phase: RefreshPhase::Failed,
                    observed: 0,
                    issues: 1,
                    message: Some(format!("Could not safely stop direct MFT: {error}")),
                    loading: None,
                };
                if let Some(token) = token {
                    api.managed_progress(token, progress);
                } else {
                    api.progress(progress);
                }
            }
            None
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::too_many_arguments,
    reason = "supervisor, ownership, shutdown and reconciliation controls are independent"
)]
async fn monitor_managed_direct(
    supervisor: api::direct::supervisor::DirectSupervisor,
    root: &Path,
    api: &Api,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    limit: Duration,
    background: bool,
    reconcile_interval: Duration,
    token: Option<&api::ManagedBackendToken>,
) -> Option<String> {
    monitor_managed_direct_with_start(
        supervisor,
        root,
        api,
        stop,
        limit,
        background,
        reconcile_interval,
        token,
        |api, root, instance| api.start_background_direct(root, instance),
    )
    .await
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::too_many_arguments,
    reason = "the injected start operation is independent of supervisor controls"
)]
async fn monitor_managed_direct_with_start(
    supervisor: api::direct::supervisor::DirectSupervisor,
    root: &Path,
    api: &Api,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    limit: Duration,
    background: bool,
    reconcile_interval: Duration,
    token: Option<&api::ManagedBackendToken>,
    start_background: impl Fn(&Api, &Path, &str) -> io::Result<bool>,
) -> Option<String> {
    use api::direct::supervisor::DirectSupervisorStatus;
    let report = |progress| {
        if let Some(token) = token {
            api.managed_progress(token, progress);
        } else {
            api.progress(progress);
        }
    };
    let mut status = supervisor.subscribe();
    let mut recovery = DirectRecovery::default();
    let mut deferred_background = None;
    let mut periodic: Option<(String, tokio::time::Instant)> = None;
    loop {
        if *stop.borrow() {
            supervisor.shutdown().await;
            return None;
        }
        let current = status.borrow_and_update().clone();
        let ready_for_background = matches!(current, DirectSupervisorStatus::Ready { .. });
        let recovering = matches!(current, DirectSupervisorStatus::Recovering { .. });
        match current {
            DirectSupervisorStatus::Starting => {
                deferred_background = None;
                periodic = None;
            }
            DirectSupervisorStatus::Ready { instance } => {
                recovery.ready();
                api.direct_ready_progress(root, &instance);
                if background {
                    match start_background(api, root, &instance) {
                        Ok(true) => deferred_background = None,
                        Ok(false) => deferred_background = Some(instance.clone()),
                        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                            let _ = supervisor.restarter().try_restart_after_change(&instance);
                            deferred_background = None;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            deferred_background = None
                        }
                        Err(error) => {
                            return drain_direct_for_fallback(
                                supervisor,
                                root,
                                api,
                                stop,
                                token,
                                format!("could not start direct MFT traversal: {error}"),
                            )
                            .await;
                        }
                    }
                    if api
                        .background_direct_finished(root, &instance)
                        .unwrap_or(false)
                    {
                        let now = tokio::time::Instant::now();
                        if periodic
                            .as_ref()
                            .is_none_or(|(current, _)| current != &instance)
                        {
                            periodic = Some((instance.clone(), now + reconcile_interval));
                        }
                        if periodic
                            .as_ref()
                            .is_some_and(|(_, deadline)| now >= *deadline)
                        {
                            let delay = if supervisor
                                .restarter()
                                .try_restart_after_change(&instance)
                                .is_ok()
                            {
                                reconcile_interval
                            } else {
                                Duration::from_secs(1)
                            };
                            periodic = Some((instance.clone(), now + delay));
                        }
                    } else {
                        periodic = None;
                    }
                }
            }
            DirectSupervisorStatus::Recovering { message } => {
                deferred_background = None;
                periodic = None;
                if recovery.failed(Instant::now(), limit) {
                    return drain_direct_for_fallback(
                        supervisor,
                        root,
                        api,
                        stop,
                        token,
                        format!("direct MFT recovery did not succeed: {message}"),
                    )
                    .await;
                }
                report(api::Progress {
                    root: root.to_owned(),
                    phase: RefreshPhase::Scanning,
                    observed: 0,
                    issues: 1,
                    message: Some(format!("Restarting direct MFT: {message}")),
                    loading: None,
                });
            }
            DirectSupervisorStatus::Stopping { message } => {
                deferred_background = None;
                periodic = None;
                recovery.ready();
                report(api::Progress {
                    root: root.to_owned(),
                    phase: RefreshPhase::Queued,
                    observed: 0,
                    issues: 0,
                    message: Some(format!("Waiting for direct MFT worker to stop: {message}")),
                    loading: None,
                });
            }
            DirectSupervisorStatus::WaitingForChanges { .. } => {
                deferred_background = None;
                periodic = None;
                recovery.ready();
                report(api::Progress {
                    root: root.to_owned(),
                    phase: RefreshPhase::Queued,
                    observed: 0,
                    issues: 0,
                    message: Some("Waiting to process the next direct MFT change batch".into()),
                    loading: None,
                });
            }
            DirectSupervisorStatus::Stopped => {
                return Some("direct MFT supervisor stopped".into());
            }
            DirectSupervisorStatus::StorageExhausted { message } => {
                return drain_direct_for_fallback(
                    supervisor,
                    root,
                    api,
                    stop,
                    token,
                    format!("direct MFT temporary storage is full: {message}"),
                )
                .await;
            }
        }
        let recovery_wait = recovery
            .since
            .map_or(limit, |since| limit.saturating_sub(since.elapsed()));
        tokio::select! {
            _ = stop.changed() => { supervisor.shutdown().await; return None; }
            changed = status.changed() => {
                if changed.is_err() {
                    return drain_direct_for_fallback(
                        supervisor, root, api, stop, token,
                        "direct MFT supervisor stopped".into(),
                    ).await;
                }
            }
            _ = tokio::time::sleep(recovery_wait), if recovering => {}
            _ = tokio::time::sleep(Duration::from_millis(500)), if deferred_background.is_some() => {
                if let Some(instance) = deferred_background.take() {
                    match start_background(api, root, &instance) {
                        Ok(true) => {},
                        Ok(false) => deferred_background = Some(instance),
                        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                            let _ = supervisor.restarter().try_restart_after_change(&instance);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                        Err(error) => {
                            return drain_direct_for_fallback(
                                supervisor, root, api, stop, token,
                                format!("could not start direct MFT traversal: {error}"),
                            ).await;
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)), if background && ready_for_background && deferred_background.is_none() => {}
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct DirectStartupRegistration {
    api: Api,
    root: PathBuf,
    instance: String,
    armed: bool,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Drop for DirectStartupRegistration {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.api.detach_direct_instance(&self.root, &self.instance);
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn retire_legacy_for_direct(
    walk: &RefreshHandle,
    root: PathBuf,
    expected: zdirstat::index::Revision,
    sender: &api::direct::mft::DirectRequestSender,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    if sender.startup_status().continuity != api::direct::mft::DirectContinuity::Fenced {
        return Err("direct MFT continuity is not established".into());
    }
    if !sender.migration_metadata_complete() {
        return Err("direct MFT metadata is incomplete".into());
    }
    let observed = sender
        .retirement_guard()
        .map_err(|error| error.to_string())?;
    let fenced = sender.clone();
    let source_guard: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
        fenced.startup_status().continuity != api::direct::mft::DirectContinuity::Fenced
            || !fenced.migration_metadata_complete()
            || observed()
    });
    retire_legacy_verified(walk, root, expected, sender, stop, source_guard).await
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn retire_legacy_verified(
    walk: &RefreshHandle,
    root: PathBuf,
    expected: zdirstat::index::Revision,
    sender: &api::direct::mft::DirectRequestSender,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    source_guard: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let verified = tokio::select! {
        _ = stop.changed() => return Err("service is stopping".into()),
        result = tokio::time::timeout(Duration::from_secs(5), sender.verify()) => matches!(result, Ok(Ok(()))),
    };
    if !verified {
        return Err("direct MFT root changed before migration".into());
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));
    let mut retirement = walk
        .retire_root_guarded(root, expected, Arc::clone(&cancelled), Some(source_guard))
        .map_err(|error| error.to_string())?;
    loop {
        tokio::select! {
            _ = stop.changed() => {
                cancelled.store(true, Ordering::Release);
                let _ = retirement.await;
                return Err("service is stopping".into());
            },
            result = &mut retirement => match result {
                Ok(Ok(_)) => break,
                Ok(Err(message)) => return Err(message),
                Err(_) => return Err("index retirement worker stopped".into()),
            },
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                let verified = tokio::select! {
                    _ = stop.changed() => {
                        cancelled.store(true, Ordering::Release);
                        let _ = retirement.await;
                        return Err("service is stopping".into());
                    },
                    result = tokio::time::timeout(Duration::from_secs(5), sender.verify()) => matches!(result, Ok(Ok(()))),
                };
                if !verified {
                    cancelled.store(true, Ordering::Release);
                    // Wait for rollback before allowing the walk fallback to
                    // reuse this index. A commit that already won the race is
                    // still reported as a failed handoff below.
                    let _ = retirement.await;
                    return Err("direct MFT root changed during migration".into());
                }
            }
        }
    }
    let verified = tokio::select! {
        _ = stop.changed() => return Err("service is stopping".into()),
        result = tokio::time::timeout(Duration::from_secs(5), sender.verify()) => matches!(result, Ok(Ok(()))),
    };
    if verified {
        Ok(())
    } else {
        Err("direct MFT root changed during migration".into())
    }
}

/// Keep the legacy index until a supervised direct generation completes.
/// If the generation changes, wait for its replacement instead of deleting
/// the only retained data or abandoning the live direct service.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn retire_after_direct_traversal(
    api: Api,
    walk: RefreshHandle,
    direct_root: PathBuf,
    legacy_root: PathBuf,
    expected: zdirstat::index::Revision,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut retry = Duration::from_millis(250);
    let mut incomplete_instance = None::<String>;
    loop {
        if *stop.borrow() {
            return;
        }
        if let Some(source) = api.bridge_direct_source(&direct_root)
            && incomplete_instance.as_deref() != Some(source.instance.as_str())
        {
            let completed = tokio::select! {
                _ = stop.changed() => return,
                result = api.wait_for_background_direct(&direct_root, &source.instance) => result,
            };
            if completed.is_ok() {
                if source.sender.startup_status().continuity
                    != api::direct::mft::DirectContinuity::Fenced
                {
                    eprintln!(
                        "zdirstat: retaining legacy index because direct MFT continuity is not established"
                    );
                    incomplete_instance = Some(source.instance);
                    continue;
                }
                if !source.sender.migration_metadata_complete() {
                    eprintln!(
                        "zdirstat: retaining legacy index because direct MFT root or entry metadata is incomplete"
                    );
                    incomplete_instance = Some(source.instance);
                    continue;
                }
                match retire_legacy_for_direct(
                    &walk,
                    legacy_root.clone(),
                    expected,
                    &source.sender,
                    &mut stop,
                )
                .await
                {
                    Ok(()) => return,
                    Err(message) if message.contains("indexed root is no longer present") => return,
                    Err(message) if !*stop.borrow() => {
                        eprintln!(
                            "zdirstat: retaining legacy index while direct MFT migration retries: {message}"
                        );
                    }
                    Err(_) => return,
                }
            }
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(retry) => {},
        }
        retry = (retry * 2).min(Duration::from_secs(30));
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn fallback_to_walk(
    root: &Path,
    api: &Api,
    token: &api::ManagedBackendToken,
    walk: &RefreshHandle,
    on_demand: bool,
    stop: &tokio::sync::watch::Receiver<bool>,
    message: &str,
) {
    if *stop.borrow() {
        return;
    }
    let admitted = api.admit_managed_walk(token, root, || {
        if *stop.borrow() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "service stopped",
            ));
        }
        if on_demand {
            walk.add_root_on_demand(root.to_owned())
        } else {
            walk.add_root(root.to_owned())
        }
    });
    match admitted {
        Ok(_) => {
            eprintln!("direct MFT unavailable for {root:?}; using walk: {message}");
            zdirstat::scan::record_managed_mft_fallback();
        }
        Err(error)
            if error
                .get_ref()
                .is_some_and(|source| source.is::<api::StaleManagedBackend>()) =>
        {
            eprintln!("discarding obsolete direct MFT fallback: {error}");
        }
        Err(error) => {
            api.managed_progress(
                token,
                api::Progress {
                    root: root.to_owned(),
                    phase: RefreshPhase::Failed,
                    observed: 0,
                    issues: 1,
                    message: Some(error.to_string()),
                    loading: None,
                },
            );
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn stop_direct_candidate(
    candidate: &mut api::direct::supervisor::DirectCandidate,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *stop.borrow() {
        return false;
    }
    tokio::select! {
        _ = stop.changed() => false,
        _ = candidate.shutdown() => !*stop.borrow(),
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::too_many_arguments,
    reason = "service mode and root policy are independent"
)]
pub(super) async fn classify_managed_root(
    root: PathBuf,
    token: api::ManagedBackendToken,
    #[cfg(windows)] selected: Option<api::direct::supervisor::SelectedDirectRoot>,
    legacy: Option<(PathBuf, zdirstat::index::Revision)>,
    api: Api,
    walk: RefreshHandle,
    observations_per_second: usize,
    estimate_initial_rate: bool,
    on_demand: bool,
    background: bool,
    reconcile_interval: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    use api::direct::supervisor::{DirectCandidate, DirectCandidateState};
    let fallback_stop = stop.clone();
    let fallback = |message: String| {
        fallback_to_walk(
            &root,
            &api,
            &token,
            &walk,
            on_demand,
            &fallback_stop,
            &message,
        )
    };
    #[cfg(windows)]
    let candidate = selected
        .ok_or_else(|| std::io::Error::other("configured root identity could not be pinned"))
        .and_then(|selected| {
            if selected.root() != root {
                return Err(std::io::Error::other(
                    "configured root changed during selection",
                ));
            }
            DirectCandidate::observed_selected_with_policy(
                selected,
                1_000_000,
                8,
                observations_per_second,
                Duration::from_secs(1),
                estimate_initial_rate,
            )
        });
    #[cfg(unix)]
    let candidate = DirectCandidate::observed_with_policy(
        root.clone(),
        1_000_000,
        8,
        observations_per_second,
        Duration::from_secs(1),
        estimate_initial_rate,
    );
    let mut candidate = match candidate {
        Ok(candidate) => candidate,
        Err(error) => {
            fallback(error.to_string());
            return;
        }
    };
    let candidate_root = candidate.root().to_owned();
    let Some(sender) = candidate.sender() else {
        if !stop_direct_candidate(&mut candidate, &mut stop).await {
            return;
        }
        fallback("direct MFT candidate stopped".into());
        return;
    };
    // A legacy root remains available through its committed index until the
    // retirement transaction and reset watermark have both completed.
    let mut registration = if legacy.is_none() {
        match api.attach_managed_direct(candidate_root.clone(), sender.clone(), &token) {
            Ok(instance) => Some(DirectStartupRegistration {
                api: api.clone(),
                root: candidate_root.clone(),
                instance,
                armed: true,
            }),
            Err(error) => {
                if !stop_direct_candidate(&mut candidate, &mut stop).await {
                    return;
                }
                fallback(error.to_string());
                return;
            }
        }
    } else {
        None
    };
    loop {
        let state = tokio::select! {
            _ = stop.changed() => {
                candidate.shutdown().await;
                return;
            }
            state = candidate.wait_for(Duration::from_millis(250)) => state,
        };
        match state {
            DirectCandidateState::Starting => {
                let observed = candidate
                    .startup_status()
                    .map_or(0, |status| status.entries_inspected);
                api.managed_progress(
                    &token,
                    api::Progress {
                        root: root.clone(),
                        phase: RefreshPhase::Scanning,
                        observed,
                        issues: 0,
                        message: Some("Checking direct MFT root".into()),
                        loading: Some(zdirstat::loading::LoadingProgress {
                            kind: zdirstat::loading::LoadingKind::RemoteMftRoot,
                            completed: observed,
                            total: None,
                        }),
                    },
                );
            }
            DirectCandidateState::Failed { message } => {
                drop(registration.take());
                if !stop_direct_candidate(&mut candidate, &mut stop).await {
                    return;
                }
                fallback(message);
                return;
            }
            DirectCandidateState::Ready => break,
        }
    }
    if legacy.is_some() {
        if !background {
            if !stop_direct_candidate(&mut candidate, &mut stop).await {
                return;
            }
            fallback(
                "existing index retained until a background direct traversal is available".into(),
            );
            return;
        }
        let checked = tokio::select! {
            _ = stop.changed() => {
                candidate.shutdown().await;
                return;
            }
            result = tokio::time::timeout(Duration::from_secs(5), candidate.verify_for_migration()) => result,
        };
        if !matches!(checked, Ok(Ok(()))) {
            drop(registration.take());
            if !stop_direct_candidate(&mut candidate, &mut stop).await {
                return;
            }
            fallback("direct MFT candidate could not be verified for migration".into());
            return;
        }
        let instance =
            match api.attach_managed_direct(candidate_root.clone(), sender.clone(), &token) {
                Ok(instance) => instance,
                Err(error) => {
                    if !stop_direct_candidate(&mut candidate, &mut stop).await {
                        return;
                    }
                    fallback(error.to_string());
                    return;
                }
            };
        registration = Some(DirectStartupRegistration {
            api: api.clone(),
            root: candidate_root.clone(),
            instance: instance.clone(),
            armed: true,
        });
    }
    let mut registration = match registration {
        Some(registration) => registration,
        None => match api.attach_managed_direct(candidate_root.clone(), sender, &token) {
            Ok(instance) => DirectStartupRegistration {
                api: api.clone(),
                root: candidate_root,
                instance,
                armed: true,
            },
            Err(error) => {
                if !stop_direct_candidate(&mut candidate, &mut stop).await {
                    return;
                }
                fallback(error.to_string());
                return;
            }
        },
    };
    let supervisor =
        match candidate.supervise_registered(api.clone(), registration.instance.clone()) {
            Ok(supervisor) => {
                registration.armed = false;
                supervisor
            }
            Err(error) => {
                drop(registration);
                if !stop_direct_candidate(&mut candidate, &mut stop).await {
                    return;
                }
                fallback(error.to_string());
                return;
            }
        };
    let (migration_stop, migration_stopped) = tokio::sync::watch::channel(false);
    let migration = legacy.map(|(legacy_root, expected)| {
        let api = api.clone();
        let walk = walk.clone();
        let direct_root = registration.root.clone();
        tokio::spawn(async move {
            retire_after_direct_traversal(
                api,
                walk,
                direct_root,
                legacy_root,
                expected,
                migration_stopped,
            )
            .await;
        })
    });
    let result = monitor_managed_direct(
        supervisor,
        &registration.root,
        &api,
        &mut stop,
        Duration::from_secs(15),
        background,
        reconcile_interval,
        Some(&token),
    )
    .await;
    migration_stop.send_replace(true);
    if let Some(migration) = migration {
        let _ = migration.await;
    }
    if let Some(message) = result {
        fallback(message);
    }
}

#[cfg(windows)]
pub(super) fn select_configured_root(
    root: &std::path::Path,
    selections: &[Option<api::direct::supervisor::SelectedDirectRoot>],
) -> Option<api::direct::supervisor::SelectedDirectRoot> {
    if selections.iter().any(Option::is_none) {
        return None;
    }
    let mut matching = selections
        .iter()
        .flatten()
        .filter(|selected| selected.root() == root);
    let first = matching.next().cloned();
    if matching.next().is_some() {
        None
    } else {
        first
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    shutdown: Shutdown,
    config_path: &Path,
    data_dir: &Path,
    log_dir: &Path,
    label: &str,
    config_mode: (Option<&str>, bool),
    ntfs_mft: Option<bool>,
    database_size_max: Option<u64>,
) -> RunResult {
    let config = FileConfig::read_or_default(config_path, config_mode.0, config_mode.1).map_err(
        |error| {
            format!(
                "could not read service configuration {}: {error}",
                config_path.display()
            )
        },
    )?;
    let mut settings = config
        .refresh_settings(config_path, data_dir)
        .map_err(|error| format!("could not resolve service settings: {error}"))?;
    if let Some(ntfs_mft) = ntfs_mft {
        settings.ntfs_mft = ntfs_mft;
    }
    if let Some(limit) = database_size_max {
        settings.database_size_max = Some(limit);
    }
    let listener = config.api.listener()?;
    // Validate the endpoint and client trust options before claiming readiness.
    config.api.client()?;
    let requested_database = config
        .daemon
        .index_file
        .clone()
        .unwrap_or_else(|| data_dir.join("index.sqlite3"));
    let (lease, database) =
        WriterLease::acquire_for_index(data_dir, &requested_database).map_err(|error| {
            format!(
                "could not acquire service index {}: {error}",
                requested_database.display()
            )
        })?;
    settings.index_file = Some(database.clone());
    let index = Index::open(&database).map_err(|error| {
        format!(
            "could not open service index {}: {error}",
            database.display()
        )
    })?;
    let mut control = Control::create(data_dir).map_err(|error| {
        format!(
            "could not create service control in {}: {error}",
            data_dir.display()
        )
    })?;
    #[cfg(windows)]
    let selections: Vec<_> = settings
        .roots
        .iter()
        .map(|root| {
            settings
                .ntfs_mft
                .then(|| api::direct::supervisor::SelectedDirectRoot::capture(root).ok())
                .flatten()
        })
        .collect();
    let configured = RefreshHandle::new(settings.roots.clone())?.roots();
    let internal_paths = Some(
        zdirstat::daemon::ServiceInternalPaths::register(
            data_dir,
            log_dir,
            &database,
            &configured,
        )?.ok_or("index state or log directory contains a scan root; choose separate service state and log directories")?
    );
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let classify = settings.ntfs_mft && internal_paths.is_some();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let classify = false;
    let rate = settings.observations_per_second.get() as usize;
    let estimate_initial_rate = settings.estimate_initial_walk_rate;
    let reconcile_interval = settings.reconcile_interval;
    let read = index.read()?;
    let indexed_roots = read.roots()?;
    let mut candidates = Vec::new();
    let mut walk_roots = Vec::new();
    for root in &configured {
        match classify
            .then(|| direct_candidate(root, &indexed_roots, &configured))
            .flatten()
        {
            Some(legacy) => {
                let legacy = legacy
                    .map(|path| read.root_revision(&path).map(|revision| (path, revision)))
                    .transpose()?;
                #[cfg(windows)]
                let selected = select_configured_root(root, &selections);
                candidates.push((
                    root.clone(),
                    legacy,
                    #[cfg(windows)]
                    selected,
                    #[cfg(not(windows))]
                    (),
                ));
            }
            None => walk_roots.push(root.clone()),
        }
    }
    #[cfg(windows)]
    drop(selections);
    drop(read);
    if classify {
        for root in &walk_roots {
            eprintln!(
                "retaining indexed data for {root:?}; overlapping or unresolved roots require walk"
            );
        }
    }
    let refresh = RefreshHandle::new(walk_roots)?;
    // Preserve settings.ntfs_mft so any root that falls back from the direct
    // source (e.g. a live C:\ volume with continuous OS writes) still uses
    // NTFS MFT in the persistent indexer instead of falling back to slow walk.
    let refresh_api: Arc<dyn Refresh> = if classify {
        Arc::new(ClassifiedRefresh {
            roots: configured.clone(),
            walk: ManagedRefresh(refresh.clone()),
        })
    } else {
        Arc::new(ManagedRefresh(refresh.clone()))
    };
    let api = Api::new(index.clone(), refresh_api)?;
    for root in &configured {
        api.progress(api::Progress {
            root: root.clone(),
            phase: RefreshPhase::Queued,
            observed: 0,
            issues: 0,
            message: None,
            loading: None,
        });
    }
    let bound = listener.bind(api.clone()).await.map_err(|error| {
        format!("{label}: {error}. If the other scope owns this port, change [api].port in {config_path:?}")
    })?;
    let commit_api = api.clone();
    let progress_api = api.clone();
    let preview_api = api.clone();
    let wanted_api = api.clone();
    let runtime = Runtime::start_revisions_with_conditional_preview(
        index,
        settings,
        refresh.clone(),
        move |commits| Ok(commit_api.publish_revisions(commits)?),
        move |progress| {
            progress_api.progress(progress.into());
        },
        move |preview| preview_api.preview(preview),
        move || wanted_api.has_preview_subscribers(),
    )?;
    let (classification_stop, stopped) = tokio::sync::watch::channel(false);
    let mut classifications = Vec::new();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if classify {
        for candidate in candidates {
            #[cfg(windows)]
            let (root, legacy, selected) = candidate;
            #[cfg(not(windows))]
            let (root, legacy, ()) = candidate;
            let token = api.begin_managed_classification(&root)?;
            classifications.push(tokio::spawn(classify_managed_root(
                root,
                token,
                #[cfg(windows)]
                selected,
                legacy,
                api.clone(),
                refresh.clone(),
                rate,
                estimate_initial_rate,
                false,
                true,
                reconcile_interval,
                stopped.clone(),
            )));
        }
    }
    let endpoint = config.api.endpoint();
    control.mark_ready(endpoint.clone())?;
    shutdown.running()?;
    eprintln!(
        "zdirstat {label} ready at {endpoint}; listening on {:?}",
        bound.addresses()
    );
    let result = bound.serve(shutdown.wait(&control)).await;
    classification_stop.send_replace(true);
    for mut task in classifications {
        if tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
    drop(runtime);
    drop(internal_paths);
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
        WriterLease::ensure_stopped(&data)?;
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
    run_mode(matches, false)
}

pub fn run_service(matches: &ArgMatches) -> RunResult {
    run_mode(matches, true)
}

fn run_mode(matches: &ArgMatches, service: bool) -> RunResult {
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
    let log_dir = matches.get_one::<PathBuf>("log-dir").map_or_else(
        || Ok(std::env::temp_dir().join("zdirstat")),
        |path| absolute(path.clone(), "--log-dir"),
    )?;
    let config_hash = matches.get_one::<String>("config-sha256").cloned();
    let allow_default_config = service
        && matches.value_source("config").is_none()
        && matches.value_source("service-manager").is_none();
    let name = matches.get_one::<String>("service-name").unwrap();
    let label = format!("{manager} {scope} instance {name}");
    let scm_name = (manager == "windows" && system).then(|| name.clone());
    let parent = zdirstat::telemetry::Context::current();
    let ntfs_mft = matches
        .get_one::<String>("scan-method")
        .map(|v| v != "walk");
    let database_size_max = matches.get_one::<u64>("database-size-max").copied();
    #[cfg(windows)]
    let managed_user = scope == "user"
        && matches.value_source("service-manager")
            == Some(clap_builder::parser::ValueSource::CommandLine);
    service::supervise(scm_name, move |shutdown| {
        let _parent = parent.attach();
        fs::create_dir_all(&data).map_err(|error| {
            format!(
                "could not open service data directory {}: {error}",
                data.display()
            )
        })?;
        #[cfg(windows)]
        let privileged_log = shutdown.is_windows_managed(false);
        #[cfg(not(windows))]
        let privileged_log = false;
        let _log = service::redirect_logs(&log_dir, privileged_log).map_err(|error| {
            format!(
                "could not open service logs in {}: {error}",
                log_dir.display()
            )
        })?;
        #[cfg(windows)]
        let _cpu_limit = if shutdown.is_windows_managed(managed_user) {
            let limit = service::limit_cpu()?;
            eprintln!(
                "managed service CPU limit: 5% of total processor capacity; below-normal priority"
            );
            Some(limit)
        } else {
            None
        };
        env::set_current_dir(&data)?;
        let result = asynchronous()?.block_on(serve(
            shutdown,
            &config,
            &data,
            &log_dir,
            &label,
            (config_hash.as_deref(), allow_default_config),
            ntfs_mft,
            database_size_max,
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

    #[cfg(windows)]
    #[test]
    fn classified_refresh_maps_equivalent_walk_root_without_widening_scope() {
        use zdirstat::api::{Refresh, RefreshReply};
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let handle = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        handle.add_root(root.clone()).unwrap();
        let stored = handle.roots().pop().unwrap();
        assert_ne!(stored, root);
        let refresh = super::ClassifiedRefresh {
            roots: vec![root.clone()],
            walk: super::ManagedRefresh(handle),
        };
        assert_eq!(refresh.walk_root(&root), Some(stored));
        assert_eq!(refresh.request(&root), RefreshReply::AlreadyPending);
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        assert!(refresh.force(&root, completion).is_some());
        let (completion, _receiver) = tokio::sync::oneshot::channel();
        assert!(!refresh.reconcile_path(&root, &root.join("..").join("outside"), completion));
    }

    #[test]
    fn observation_rate_uses_process_then_dotenv_and_rejects_zero() {
        use zdirstat::util::env::Environment;
        let temp = tempfile::tempdir().unwrap();
        let dotenv = temp.path().join(".env");
        std::fs::write(&dotenv, "ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND=9\n").unwrap();
        let environment = Environment::from_process([]).with_dotenv(&dotenv).unwrap();
        assert_eq!(
            super::observation_rate(&environment)
                .unwrap()
                .unwrap()
                .get(),
            9
        );
        let environment = Environment::from_process([(
            "ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND".into(),
            " 4 ".into(),
        )])
        .with_dotenv(&dotenv)
        .unwrap();
        assert_eq!(
            super::observation_rate(&environment)
                .unwrap()
                .unwrap()
                .get(),
            4
        );
        let environment = Environment::from_process([(
            "ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND".into(),
            "0".into(),
        )])
        .with_dotenv(&dotenv)
        .unwrap();
        assert!(super::observation_rate(&environment).is_err());
    }

    #[test]
    fn explicit_managed_rate_disables_initial_estimation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(&path, "[daemon]\nobservations_per_second = 321\n").unwrap();
        let config = FileConfig::read(&path).unwrap();
        let settings = config.refresh_settings(&path, temp.path()).unwrap();
        assert!(!settings.estimate_initial_walk_rate);
        if std::env::var_os("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND").is_none() {
            assert_eq!(settings.observations_per_second.get(), 321);
        }
    }

    #[test]
    fn foreground_service_uses_defaults_only_for_an_implicit_missing_config() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let config = FileConfig::read_or_default(&path, None, true).unwrap();
        assert_eq!(
            config.daemon.resolved_roots().unwrap(),
            vec![crate::index_cli::default_root().unwrap()]
        );
        assert!(FileConfig::read_or_default(&path, None, false).is_err());
        assert!(FileConfig::read_or_default(&path, Some("expected"), true).is_err());
        std::fs::write(&path, "[api]\nport = 8118\n").unwrap();
        assert_eq!(
            FileConfig::read(&path)
                .unwrap()
                .daemon
                .resolved_roots()
                .unwrap(),
            vec![crate::index_cli::default_root().unwrap()]
        );
        std::fs::write(&path, "[daemon]\nroots = []\n").unwrap();
        assert!(
            FileConfig::read_or_default(&path, None, true)
                .unwrap()
                .daemon
                .resolved_roots()
                .unwrap()
                .is_empty()
        );
        #[cfg(windows)]
        {
            std::fs::write(
                &path,
                "daemon = { roots = ['C:', 'C:\\', '\\\\?\\C:\\'] }\n",
            )
            .unwrap();
            assert_eq!(
                FileConfig::read(&path)
                    .unwrap()
                    .daemon
                    .resolved_roots()
                    .unwrap(),
                vec![
                    std::path::PathBuf::from(r"C:\"),
                    std::path::PathBuf::from(r"C:\"),
                    std::path::PathBuf::from(r"C:\"),
                ]
            );
        }
        std::fs::write(&path, "[daemon\n").unwrap();
        assert!(FileConfig::read_or_default(&path, None, true).is_err());
        #[cfg(unix)]
        {
            let dangling = temp.path().join("dangling.toml");
            std::os::unix::fs::symlink(temp.path().join("missing.toml"), &dangling).unwrap();
            assert!(FileConfig::read_or_default(&dangling, None, true).is_err());
        }
    }

    #[test]
    fn legacy_index_overlap_blocks_direct_migration_in_either_direction() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("child").join("nested")).unwrap();
        std::fs::create_dir(root.join("sibling")).unwrap();
        let indexed = vec![root.join("child")];
        assert!(super::legacy_direct_candidate(&root, &indexed).is_none());
        assert!(
            super::legacy_direct_candidate(&root.join("child").join("nested"), &indexed).is_none()
        );
        assert_eq!(
            super::legacy_direct_candidate(&root.join("sibling"), &indexed),
            Some(None)
        );
        assert_eq!(
            super::legacy_direct_candidate(&root.join("child"), &indexed),
            Some(Some(indexed[0].clone()))
        );
        assert!(
            super::legacy_direct_candidate(&root.join("sibling"), &[root.join("missing")])
                .is_none()
        );
        assert!(
            super::legacy_direct_candidate(
                &root.join("child"),
                &[indexed[0].clone(), indexed[0].clone()]
            )
            .is_none()
        );
    }

    #[test]
    fn configured_overlaps_block_direct_even_before_any_root_is_indexed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let child = root.join("child");
        let sibling = temp.path().join("sibling");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let configured = vec![root.clone(), child.clone(), sibling.clone()];
        assert!(super::direct_candidate(&root, &[], &configured).is_none());
        assert!(super::direct_candidate(&child, &[], &configured).is_none());
        assert_eq!(
            super::direct_candidate(&sibling, &[], &configured),
            Some(None)
        );

        let alias = child.join("..");
        assert!(super::direct_candidate(&root, &[], &[root.clone(), alias]).is_none());
        assert!(super::direct_candidate(&root, &[], &[root.clone(), root.clone()]).is_none());
        #[cfg(unix)]
        {
            let link = temp.path().join("root-link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert!(super::direct_candidate(&root, &[], &[root.clone(), link]).is_none());
        }
        assert!(
            super::direct_candidate(&sibling, &[], &[sibling.clone(), root.join("missing")])
                .is_none()
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn repeated_direct_failures_fall_back_but_recovery_resets_the_window() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut recovery = super::DirectRecovery::default();
        let limit = Duration::from_secs(15);
        assert!(!recovery.failed(start, limit));
        assert!(!recovery.failed(start + Duration::from_secs(14), limit));
        recovery.ready();
        assert!(!recovery.failed(start + Duration::from_secs(15), limit));
        assert!(!recovery.failed(start + Duration::from_secs(29), limit));
        assert!(recovery.failed(start + Duration::from_secs(30), limit));
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn direct_recovery_deadline_does_not_wait_for_another_retry() {
        use std::{
            io,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::Duration,
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api = zdirstat::api::Api::new(index, Arc::new(super::ManagedRefresh(walk))).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = zdirstat::api::direct::supervisor::DirectSupervisor::start(
            api.clone(),
            root.clone(),
            {
                let attempts = attempts.clone();
                move || {
                    attempts.fetch_add(1, Ordering::AcqRel);
                    Err(io::Error::other("device unavailable"))
                }
            },
        );
        let (_stop, mut stopped) = tokio::sync::watch::channel(false);
        let message = tokio::time::timeout(
            Duration::from_secs(2),
            super::monitor_managed_direct(
                supervisor,
                &root,
                &api,
                &mut stopped,
                Duration::from_millis(30),
                false,
                Duration::from_secs(900),
                None,
            ),
        )
        .await
        .expect("recovery waited for the supervisor's 250 ms retry")
        .expect("recovery must fall back");
        assert!(message.contains("recovery did not succeed"));
        assert_eq!(attempts.load(Ordering::Acquire), 1);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn background_start_failure_drains_worker_before_walk_admission() {
        background_start_failure_case(false).await;
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn service_stop_interrupts_background_failure_without_walk_admission() {
        background_start_failure_case(true).await;
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    async fn background_start_failure_case(interrupt: bool) {
        use std::{
            io,
            ops::ControlFlow,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::Duration,
        };
        use zdirstat::api::{
            self,
            direct::mft::{DirectQuery, DirectoryProgress, QueryPage},
        };
        struct Source;
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<zdirstat::index::IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<zdirstat::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api = api::Api::new(index, Arc::new(super::ManagedRefresh(walk.clone()))).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let (entered, blocked) = tokio::sync::oneshot::channel();
        let entered = Arc::new(std::sync::Mutex::new(Some(entered)));
        let exited = Arc::new(AtomicBool::new(false));
        let supervisor =
            api::direct::supervisor::DirectSupervisor::start(api.clone(), root.clone(), {
                let exited = exited.clone();
                move || {
                    let wait = wait.lock().unwrap().take().unwrap();
                    let entered = entered.lock().unwrap().take().unwrap();
                    let exited = exited.clone();
                    api::direct::mft::spawn_direct_worker(2, move |requests| {
                        api::direct::mft::serve_direct_requests(&mut Source, requests);
                        let _ = entered.send(());
                        let _ = wait.recv();
                        exited.store(true, Ordering::Release);
                        Ok(())
                    })
                }
            });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                *status.borrow_and_update(),
                api::direct::supervisor::DirectSupervisorStatus::Ready { .. }
            ) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let monitor_root = root.clone();
        let monitor_api = api.clone();
        let monitor_walk = walk.clone();
        let mut monitor = tokio::spawn(async move {
            let result = super::monitor_managed_direct_with_start(
                supervisor,
                &monitor_root,
                &monitor_api,
                &mut stopped,
                Duration::from_secs(5),
                true,
                Duration::from_secs(900),
                None,
                |_, _, _| Err(io::Error::other("injected background start failure")),
            )
            .await;
            if let Some(message) = &result {
                // The test's synthetic supervisor attaches without a managed
                // token. Reserve a new token after it has detached, then use
                // the real walk-admission function.
                let token = monitor_api
                    .begin_managed_classification(&monitor_root)
                    .unwrap();
                super::fallback_to_walk(
                    &monitor_root,
                    &monitor_api,
                    &token,
                    &monitor_walk,
                    false,
                    &stopped,
                    message,
                );
            }
            result
        });
        tokio::time::timeout(Duration::from_secs(5), blocked)
            .await
            .unwrap()
            .unwrap();
        assert!(api.bridge_direct_source(&root).is_some());
        assert!(walk.roots().is_empty());
        assert!(!exited.load(Ordering::Acquire));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut monitor)
                .await
                .is_err()
        );
        if interrupt {
            stop.send_replace(true);
            assert!(
                tokio::time::timeout(Duration::from_secs(3), &mut monitor)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_none()
            );
            assert!(walk.roots().is_empty());
            release.send(()).unwrap();
        } else {
            release.send(()).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(3), &mut monitor)
                .await
                .unwrap()
                .unwrap();
            assert!(
                result
                    .unwrap()
                    .contains("injected background start failure")
            );
            assert_eq!(walk.roots(), vec![root]);
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while !exited.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn managed_direct_waits_for_failed_worker_before_fallback() {
        use std::{sync::Arc, time::Duration};
        use zdirstat::api::{
            self,
            direct::supervisor::{DirectSupervisor, DirectSupervisorStatus},
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api = api::Api::new(index, Arc::new(super::ManagedRefresh(walk))).unwrap();
        let (existing, _requests) = api::direct::mft::direct_request_channel(1).unwrap();
        let instance = api.attach_direct(root.clone(), existing).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), move || {
            let wait = wait.lock().unwrap().take().unwrap();
            api::direct::mft::spawn_direct_worker(1, move |_requests| {
                let _ = wait.recv();
                Ok(())
            })
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(
                *status.borrow_and_update(),
                DirectSupervisorStatus::Stopping { .. }
            ) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (_stop, mut stopped) = tokio::sync::watch::channel(false);
        let monitor_api = api.clone();
        let monitor_root = root.clone();
        let mut monitor = tokio::spawn(async move {
            super::monitor_managed_direct(
                supervisor,
                &monitor_root,
                &monitor_api,
                &mut stopped,
                Duration::from_millis(30),
                false,
                Duration::from_secs(900),
                None,
            )
            .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut monitor)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        let failure = tokio::time::timeout(Duration::from_secs(3), monitor)
            .await
            .unwrap()
            .unwrap();
        assert!(failure.is_some());
        assert_eq!(api.bridge_direct_source(&root).unwrap().instance, instance);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn managed_direct_source_is_detached_after_persistent_recovery_failure() {
        use std::{
            io,
            ops::ControlFlow,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use zdirstat::api::{
            self,
            direct::mft::{DirectQuery, DirectoryProgress, QueryPage},
        };

        struct Source(Arc<AtomicBool>, bool);
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                if self.0.load(Ordering::Acquire) {
                    Ok(())
                } else if self.1 {
                    Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "temporary reserve exhausted",
                    ))
                } else {
                    Err(io::Error::other("device unavailable"))
                }
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<zdirstat::index::IndexedEntry>>> {
                unreachable!()
            }
            fn lookup(&self, _: u64) -> io::Result<zdirstat::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                unreachable!()
            }
        }

        for storage_full in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            std::fs::create_dir(&root).unwrap();
            let root = dunce::canonicalize(root).unwrap();
            let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
            let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
            let api = api::Api::new(index, Arc::new(super::ManagedRefresh(walk.clone()))).unwrap();
            let valid = Arc::new(AtomicBool::new(true));
            let attempts = Arc::new(AtomicUsize::new(0));
            let supervisor =
                api::direct::supervisor::DirectSupervisor::start(api.clone(), root.clone(), {
                    let valid = valid.clone();
                    let attempts = attempts.clone();
                    move || {
                        if attempts.fetch_add(1, Ordering::AcqRel) != 0 {
                            return Err(io::Error::other("device unavailable"));
                        }
                        let valid = valid.clone();
                        api::direct::mft::spawn_direct_worker(2, move |requests| {
                            api::direct::mft::serve_direct_requests(
                                &mut Source(valid, storage_full),
                                requests,
                            );
                            Ok(())
                        })
                    }
                });
            let mut status = supervisor.subscribe();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if matches!(
                        *status.borrow_and_update(),
                        api::direct::supervisor::DirectSupervisorStatus::Ready { .. }
                    ) {
                        break;
                    }
                    status.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            let (_stop, mut stopped) = tokio::sync::watch::channel(false);
            let monitor_api = api.clone();
            let monitor_root = root.clone();
            let monitor = tokio::spawn(async move {
                super::monitor_managed_direct(
                    supervisor,
                    &monitor_root,
                    &monitor_api,
                    &mut stopped,
                    Duration::from_millis(10),
                    false,
                    Duration::from_secs(900),
                    None,
                )
                .await
            });
            let client = api::Client::in_process(api.clone());
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let status = client.status().await.unwrap();
                    if let Some(progress) = status
                        .progress
                        .iter()
                        .find(|progress| progress.root == root)
                    {
                        assert_eq!(progress.phase, api::RefreshPhase::Queued);
                        assert!(
                            progress
                                .message
                                .as_deref()
                                .unwrap()
                                .contains("completion is not established")
                        );
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            valid.store(false, Ordering::Release);
            let message = tokio::time::timeout(Duration::from_secs(3), monitor)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if storage_full {
                assert!(message.contains("temporary storage is full"));
                assert_eq!(attempts.load(Ordering::Acquire), 1);
            } else {
                assert!(message.contains("recovery did not succeed"));
            }
            assert!(
                api::Client::in_process(api.clone())
                    .direct_mft_roots()
                    .await
                    .unwrap()
                    .is_empty()
            );
            let (_stop, stopped) = tokio::sync::watch::channel(false);
            let token = api.begin_managed_classification(&root).unwrap();
            super::fallback_to_walk(&root, &api, &token, &walk, false, &stopped, &message);
            assert_eq!(walk.roots(), vec![root]);
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn background_direct_reconciles_without_a_watcher_event() {
        use std::{
            io,
            ops::ControlFlow,
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use zdirstat::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        struct Source {
            scans: Arc<AtomicUsize>,
            finish: Arc<AtomicBool>,
            file: std::path::PathBuf,
            observed_sizes: Arc<Mutex<Vec<u64>>>,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<zdirstat::index::IndexedEntry>>> {
                if !self.finish.load(Ordering::Acquire) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.scans.fetch_add(1, Ordering::AcqRel);
                self.observed_sizes
                    .lock()
                    .unwrap()
                    .push(std::fs::metadata(&self.file)?.len());
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<zdirstat::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        std::fs::write(root.join("file"), b"a").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api = zdirstat::api::Api::new(index, Arc::new(super::ManagedRefresh(walk))).unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let finish = Arc::new(AtomicBool::new(false));
        let observed_sizes = Arc::new(Mutex::new(Vec::new()));
        let supervisor = zdirstat::api::direct::supervisor::DirectSupervisor::start(
            api.clone(),
            root.clone(),
            {
                let scans = scans.clone();
                let starts = starts.clone();
                let finish = finish.clone();
                let file = root.join("file");
                let observed_sizes = observed_sizes.clone();
                move || {
                    starts.fetch_add(1, Ordering::AcqRel);
                    let scans = scans.clone();
                    let finish = finish.clone();
                    let file = file.clone();
                    let observed_sizes = observed_sizes.clone();
                    mft::spawn_direct_worker(2, move |requests| {
                        mft::serve_direct_requests(
                            &mut Source {
                                scans,
                                finish,
                                file,
                                observed_sizes,
                            },
                            requests,
                        );
                        Ok(())
                    })
                }
            },
        );
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let monitor = tokio::spawn({
            let api = api.clone();
            let root = root.clone();
            async move {
                super::monitor_managed_direct(
                    supervisor,
                    &root,
                    &api,
                    &mut stopped,
                    Duration::from_secs(15),
                    true,
                    Duration::from_secs(1),
                    None,
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while api.bridge_direct_source(&root).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            starts.load(Ordering::Acquire),
            1,
            "periodic work must not overlap an active scan"
        );
        finish.store(true, Ordering::Release);
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = api.bridge_direct_source(&root)
                    && api
                        .background_direct_finished(&root, &source.instance)
                        .unwrap_or(false)
                {
                    break source.instance;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(root.join("file"), b"longer").unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = api.bridge_direct_source(&root)
                    && source.instance != first
                    && api
                        .background_direct_finished(&root, &source.instance)
                        .unwrap_or(false)
                {
                    break source.instance;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_ne!(first, second);
        assert!(scans.load(Ordering::Acquire) >= 2);
        assert_eq!(&observed_sizes.lock().unwrap()[..2], &[1, 6]);
        stop.send_replace(true);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), monitor)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn background_continues_after_refresh_subscriber_disconnects() {
        use std::{
            io,
            ops::ControlFlow,
            path::PathBuf,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use zdirstat::api::{
            self,
            direct::mft::{DirectQuery, DirectRestartState, DirectoryProgress, QueryPage},
        };
        struct Source {
            root: PathBuf,
            sent: bool,
            scans: Arc<AtomicUsize>,
            hold_completion: bool,
            release: Arc<AtomicBool>,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<zdirstat::index::IndexedEntry>>> {
                if self.sent {
                    while self.hold_completion && !self.release.load(Ordering::Acquire) {
                        if cancelled().is_break() {
                            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    return Ok(None);
                }
                self.sent = true;
                self.scans.fetch_add(1, Ordering::AcqRel);
                Ok(Some(vec![
                    api::direct::mft::ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: api::direct::mft::LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: "fresh".into(),
                        },
                        observation: zdirstat::scan::Observation {
                            path: self.root.join("fresh"),
                            kind: zdirstat::snapshot::EntryKind::File,
                            object: None,
                            links: Some(1),
                            bytes: zdirstat::snapshot::ByteSizes {
                                apparent: zdirstat::snapshot::Bytes::Known(1),
                                allocated: zdirstat::snapshot::Bytes::Known(1),
                            },
                            observed_at: std::time::SystemTime::UNIX_EPOCH,
                            modified_at: None,
                            created_at: None,
                        },
                    }
                    .into_provisional_indexed(),
                ]))
            }
            fn lookup(&self, _: u64) -> io::Result<zdirstat::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api = api::Api::new(index.clone(), Arc::new(super::ManagedRefresh(walk))).unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let scans = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        struct ReleaseOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _release_on_drop = ReleaseOnDrop(release.clone());
        let supervisor =
            api::direct::supervisor::DirectSupervisor::start(api.clone(), root.clone(), {
                let root = root.clone();
                let starts = starts.clone();
                let scans = scans.clone();
                let release = release.clone();
                move || {
                    let hold_completion = starts.fetch_add(1, Ordering::AcqRel) == 1;
                    let root = root.clone();
                    let scans = scans.clone();
                    let release = release.clone();
                    api::direct::mft::spawn_direct_worker(2, move |requests| {
                        api::direct::mft::serve_direct_requests(
                            &mut Source {
                                root,
                                sent: false,
                                scans,
                                hold_completion,
                                release,
                            },
                            requests,
                        );
                        Ok(())
                    })
                }
            });
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let monitor_api = api.clone();
        let monitor_root = root.clone();
        let monitor = tokio::spawn(async move {
            super::monitor_managed_direct(
                supervisor,
                &monitor_root,
                &monitor_api,
                &mut stopped,
                Duration::from_secs(15),
                true,
                Duration::from_secs(900),
                None,
            )
            .await
        });
        let client = api::Client::in_process(api.clone());
        let first =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let roots = client.direct_mft_roots().await.unwrap();
                    if let Some(source) = roots.first()
                        && client.status().await.unwrap().progress.iter().any(|item| {
                            item.root == root && item.phase == api::RefreshPhase::Complete
                        })
                    {
                        break source.instance.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        let ticket = client.restart_direct_mft(&root, &first).await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client
                    .direct_mft_restart_status(&ticket)
                    .await
                    .unwrap()
                    .state
                {
                    DirectRestartState::Ready { instance } => break instance,
                    DirectRestartState::Pending => {
                        tokio::time::sleep(Duration::from_millis(20)).await
                    }
                    DirectRestartState::Failed { message } => panic!("refresh failed: {message}"),
                }
            }
        })
        .await
        .unwrap();
        let mut stream = client
            .subscribe_restarted_direct_mft(&root, &second, &ticket)
            .await
            .unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            api::direct::live::DirectLiveEvent::Batch { .. }
        ));
        drop(stream);
        release.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let roots = client.direct_mft_roots().await.unwrap();
                if roots
                    .first()
                    .is_some_and(|source| source.instance == second)
                    && scans.load(Ordering::Acquire) >= 2
                    && client
                        .status()
                        .await
                        .unwrap()
                        .progress
                        .iter()
                        .any(|item| item.root == root && item.phase == api::RefreshPhase::Complete)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("background traversal did not finish after refresh disconnect");
        assert_eq!(starts.load(Ordering::Acquire), 2);
        assert!(index.read().unwrap().roots().unwrap().is_empty());
        stop.send(true).unwrap();
        assert!(monitor.await.unwrap().is_none());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn failed_direct_candidate_is_added_to_walk_backend() {
        use std::sync::Arc;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("missing");
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api =
            zdirstat::api::Api::new(index, Arc::new(super::ManagedRefresh(walk.clone()))).unwrap();
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let token = api.begin_managed_classification(&root).unwrap();
        super::classify_managed_root(
            root.clone(),
            token,
            #[cfg(windows)]
            None,
            None,
            api.clone(),
            walk.clone(),
            100,
            false,
            false,
            false,
            std::time::Duration::from_secs(900),
            stopped,
        )
        .await;
        assert_eq!(walk.roots(), vec![root.clone()]);
        let status = zdirstat::api::Client::in_process(api)
            .status()
            .await
            .unwrap();
        assert!(status.progress.iter().any(|progress| {
            progress.root == root
                && progress.message.as_deref().is_some_and(|message| {
                    message.contains("Backend: walk; direct MFT unavailable")
                })
        }));
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn stopped_service_does_not_start_a_walk_fallback() {
        use std::sync::Arc;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("missing");
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api =
            zdirstat::api::Api::new(index, Arc::new(super::ManagedRefresh(walk.clone()))).unwrap();
        let (_stop, mut stopped) = tokio::sync::watch::channel(true);
        let supervisor = zdirstat::api::direct::supervisor::DirectSupervisor::start(
            api.clone(),
            root.clone(),
            || Err(std::io::Error::other("unavailable")),
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::monitor_managed_direct(
                supervisor,
                &root,
                &api,
                &mut stopped,
                std::time::Duration::ZERO,
                false,
                std::time::Duration::from_secs(900),
                None,
            ),
        )
        .await
        .unwrap();
        assert!(result.is_none());
        let token = api.begin_managed_classification(&root).unwrap();
        super::classify_managed_root(
            root,
            token,
            #[cfg(windows)]
            None,
            None,
            api,
            walk.clone(),
            100,
            false,
            false,
            false,
            std::time::Duration::from_secs(900),
            stopped,
        )
        .await;
        assert!(walk.roots().is_empty());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn unavailable_direct_candidate_preserves_legacy_data() {
        use std::{ops::ControlFlow, sync::Arc};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        std::fs::write(root.join("keep"), b"keep").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let expected = index.read().unwrap().root_revision(&root).unwrap();
        #[cfg(windows)]
        let selected =
            Some(zdirstat::api::direct::supervisor::SelectedDirectRoot::capture(&root).unwrap());
        std::fs::rename(&root, temp.path().join("offline")).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api =
            zdirstat::api::Api::new(index.clone(), Arc::new(super::ManagedRefresh(walk.clone())))
                .unwrap();
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let token = api.begin_managed_classification(&root).unwrap();
        super::classify_managed_root(
            root.clone(),
            token,
            #[cfg(windows)]
            selected,
            Some((root.clone(), expected)),
            api,
            walk.clone(),
            100,
            false,
            false,
            false,
            std::time::Duration::from_secs(900),
            stopped,
        )
        .await;
        assert_eq!(walk.roots(), vec![root.clone()]);
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("keep"))
                .unwrap()
                .is_some()
        );
    }

    #[cfg(windows)]
    #[test]
    fn configured_root_selection_rejects_ambiguous_or_missing_identity() {
        let temp = tempfile::tempdir().unwrap();
        let selected =
            zdirstat::api::direct::supervisor::SelectedDirectRoot::capture(temp.path()).unwrap();
        let root = selected.root().to_owned();
        assert!(super::select_configured_root(&root, &[Some(selected.clone())]).is_some());
        assert!(
            super::select_configured_root(&root, &[Some(selected.clone()), Some(selected.clone())])
                .is_none()
        );
        assert!(super::select_configured_root(&root, &[Some(selected), None]).is_none());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn legacy_index_survives_failed_and_unfenced_direct_generations() {
        use std::{
            ops::ControlFlow,
            sync::{
                Arc, Mutex,
                atomic::{AtomicU8, Ordering},
            },
            time::Duration,
        };
        use zdirstat::api::direct::mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        struct Source {
            state: Arc<AtomicU8>,
            incomplete: zdirstat::index::IndexedEntry,
            sent: bool,
        }
        impl DirectQuery for Source {
            fn verify(&self) -> std::io::Result<()> {
                if self.state.load(Ordering::Acquire) == 2 {
                    Err(std::io::Error::other("changed"))
                } else {
                    Ok(())
                }
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> std::io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> std::io::Result<Option<Vec<zdirstat::index::IndexedEntry>>> {
                match self.state.load(Ordering::Acquire) {
                    0 => Err(std::io::ErrorKind::WouldBlock.into()),
                    1 => Ok(None),
                    3 if !self.sent => {
                        self.sent = true;
                        Ok(Some(vec![self.incomplete.clone()]))
                    }
                    3 => Ok(None),
                    _ => Err(std::io::Error::other("changed")),
                }
            }
            fn lookup(&self, _: u64) -> std::io::Result<zdirstat::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(
                &mut self,
                _: usize,
            ) -> std::io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = zdirstat::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let expected = index.read().unwrap().root_revision(&root).unwrap();
        let mut incomplete = index
            .read()
            .unwrap()
            .by_path(&root, &root.join("old"))
            .unwrap()
            .unwrap();
        incomplete.entry.observed_bytes.apparent = zdirstat::snapshot::Bytes::Unknown;
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api =
            zdirstat::api::Api::new(index.clone(), Arc::new(super::ManagedRefresh(walk.clone())))
                .unwrap();
        let publish = api.clone();
        let runtime = zdirstat::daemon::Runtime::start_revisions_with_preview(
            index.clone(),
            zdirstat::daemon::Settings::default(),
            walk.clone(),
            move |revisions| {
                publish.publish_revisions(revisions)?;
                Ok(())
            },
            |_| {},
            |_| {},
        )
        .unwrap();
        let states = Arc::new(Mutex::new(Vec::<Arc<AtomicU8>>::new()));
        let supervisor = zdirstat::api::direct::supervisor::DirectSupervisor::start(
            api.clone(),
            root.clone(),
            {
                let states = states.clone();
                let incomplete = incomplete.clone();
                move || {
                    let state = Arc::new(AtomicU8::new(0));
                    states.lock().unwrap().push(state.clone());
                    let incomplete = incomplete.clone();
                    mft::spawn_direct_worker(2, move |requests| {
                        mft::serve_direct_requests(
                            &mut Source {
                                state,
                                incomplete,
                                sent: false,
                            },
                            requests,
                        );
                        Ok(())
                    })
                }
            },
        );
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let monitor = tokio::spawn({
            let mut stopped = stopped.clone();
            let api = api.clone();
            let root = root.clone();
            async move {
                super::monitor_managed_direct(
                    supervisor,
                    &root,
                    &api,
                    &mut stopped,
                    Duration::from_secs(15),
                    true,
                    Duration::from_secs(900),
                    None,
                )
                .await
            }
        });
        let mut migration = tokio::spawn(super::retire_after_direct_traversal(
            api.clone(),
            walk.clone(),
            root.clone(),
            root.clone(),
            expected,
            stopped,
        ));
        let first_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = api.bridge_direct_source(&root) {
                    match tokio::time::timeout(
                        Duration::from_millis(100),
                        api.wait_for_background_direct(&root, &source.instance),
                    )
                    .await
                    {
                        Err(_) => break source.instance,
                        Ok(Err(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        result => panic!("unexpected initial traversal state: {result:?}"),
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        states.lock().unwrap()[0].store(2, Ordering::Release);
        let (second_id, second_state) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = api.bridge_direct_source(&root)
                    && source.instance != first_id
                    && let Some(state) = states.lock().unwrap().get(1).cloned()
                {
                    break (source.instance, state);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        second_state.store(3, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match api.wait_for_background_direct(&root, &second_id).await {
                    Ok(()) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => panic!("second traversal failed: {error}"),
                }
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), &mut migration)
                .await
                .is_err()
        );
        assert_ne!(
            api.bridge_direct_source(&root)
                .unwrap()
                .sender
                .startup_status()
                .continuity,
            zdirstat::api::direct::mft::DirectContinuity::Fenced
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        second_state.store(2, Ordering::Release);
        let third_state = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(source) = api.bridge_direct_source(&root)
                    && source.instance != second_id
                    && let Some(state) = states.lock().unwrap().get(2).cloned()
                {
                    break state;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        third_state.store(1, Ordering::Release);
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), &mut migration)
                .await
                .is_err()
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), migration)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), monitor)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        drop(runtime);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn verified_direct_handoff_retires_only_its_legacy_root() {
        use std::{
            ops::ControlFlow,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use zdirstat::{
            api::{
                self,
                direct::mft::{DirectQuery, DirectoryProgress, QueryPage},
            },
            index::{IndexedEntry, Revision},
            scan::Observation,
        };
        struct Source(Arc<AtomicBool>, Arc<AtomicUsize>);
        impl DirectQuery for Source {
            fn verify(&self) -> std::io::Result<()> {
                self.1.fetch_add(1, Ordering::AcqRel);
                if self.0.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(std::io::Error::other("changed"))
                }
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> std::io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> std::io::Result<Option<Vec<IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> std::io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(
                &mut self,
                _: usize,
            ) -> std::io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("direct");
        let other = temp.path().join("other");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        std::fs::write(other.join("keep"), b"keep").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let other = dunce::canonicalize(other).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = zdirstat::index::Index::open(&database).unwrap();
        let a = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let b = index.scan(&other, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[a, b]).unwrap();
        let expected = index.read().unwrap().root_revision(&root).unwrap();
        let walk = zdirstat::daemon::RefreshHandle::new(Vec::new()).unwrap();
        let api =
            api::Api::new(index.clone(), Arc::new(super::ManagedRefresh(walk.clone()))).unwrap();
        let publish = api.clone();
        let runtime = zdirstat::daemon::Runtime::start_revisions_with_preview(
            index.clone(),
            zdirstat::daemon::Settings::default(),
            walk.clone(),
            move |revisions| {
                publish.publish_revisions(revisions)?;
                Ok(())
            },
            |_| {},
            |_| {},
        )
        .unwrap();
        let valid = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let (sender, worker) = api::direct::mft::spawn_direct_worker(2, {
            let valid = valid.clone();
            let checks = checks.clone();
            move |requests| {
                api::direct::mft::serve_direct_requests(&mut Source(valid, checks), requests);
                Ok(())
            }
        })
        .unwrap();
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        assert_eq!(
            super::retire_legacy_for_direct(&walk, root.clone(), expected, &sender, &mut stopped)
                .await
                .unwrap_err(),
            "direct MFT continuity is not established"
        );
        assert!(
            super::retire_legacy_verified(
                &walk,
                root.clone(),
                expected,
                &sender,
                &mut stopped,
                sender.retirement_guard().unwrap()
            )
            .await
            .is_err()
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        valid.store(true, Ordering::Release);
        // Hold the writer lock so verification can fail after admission but
        // before the retirement transaction commits.
        let lock = rusqlite::Connection::open(&database).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let before = checks.load(Ordering::Acquire);
        {
            let attempt = super::retire_legacy_verified(
                &walk,
                root.clone(),
                expected,
                &sender,
                &mut stopped,
                sender.retirement_guard().unwrap(),
            );
            tokio::pin!(attempt);
            tokio::select! {
                result = &mut attempt => panic!("retirement finished while locked: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
            assert!(checks.load(Ordering::Acquire) > before);
            valid.store(false, Ordering::Release);
            tokio::select! {
                result = &mut attempt => panic!("retirement finished while locked: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(450)) => {}
            }
            assert!(checks.load(Ordering::Acquire) >= before + 2);
            lock.execute_batch("ROLLBACK").unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(5), attempt)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        valid.store(true, Ordering::Release);
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        {
            let attempt = super::retire_legacy_verified(
                &walk,
                root.clone(),
                expected,
                &sender,
                &mut stopped,
                sender.retirement_guard().unwrap(),
            );
            tokio::pin!(attempt);
            tokio::select! {
                result = &mut attempt => panic!("retirement finished while locked: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
            stop.send_replace(true);
            tokio::select! {
                result = &mut attempt => panic!("stop returned before rollback: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            lock.execute_batch("ROLLBACK").unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(5), attempt)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &root.join("old"))
                .unwrap()
                .is_some()
        );
        stop.send_replace(false);
        stopped.borrow_and_update();
        super::retire_legacy_verified(
            &walk,
            root.clone(),
            expected,
            &sender,
            &mut stopped,
            sender.retirement_guard().unwrap(),
        )
        .await
        .unwrap();
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &root.join("old")).unwrap().is_none());
        assert!(read.by_path(&other, &other.join("keep")).unwrap().is_some());
        let history = read.commits_after(Revision(0), 10).unwrap();
        assert!(
            history
                .iter()
                .flat_map(|commit| &commit.roots)
                .all(|entry| entry.root != root)
        );
        assert!(
            history
                .iter()
                .flat_map(|commit| &commit.roots)
                .any(|entry| entry.root == other)
        );
        drop(read);
        sender.shutdown();
        worker.join().unwrap().unwrap();
        drop(runtime);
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

    #[test]
    fn database_size_max_flag_and_env_precedence() {
        use super::{command, resolve_database_size_max};
        use zdirstat::util::env::Environment;

        let matches = command()
            .try_get_matches_from(["zdirstat", "--database-size-max", "2.8 MiB"])
            .unwrap();
        assert_eq!(
            matches.get_one::<u64>("database-size-max").copied(),
            Some(2_936_013)
        );

        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "ZDIRSTAT_DATABASE_SIZE_MAX=\"1.1 gb\"\n").unwrap();
        let environment = Environment::from_process([(
            std::ffi::OsString::from("ZDIRSTAT_DATABASE_SIZE_MAX"),
            std::ffi::OsString::from("4 GiB"),
        )])
        .with_dotenv(&dotenv)
        .unwrap();
        assert_eq!(
            resolve_database_size_max(&environment, Some(2_000_000_000), Some("2GiB")).unwrap(),
            2_000_000_000
        );
        assert_eq!(
            resolve_database_size_max(&environment, None, Some("2GiB")).unwrap(),
            4_294_967_296
        );
        let empty_env = Environment::from_process([]).with_dotenv(&dotenv).unwrap();
        assert_eq!(
            resolve_database_size_max(&empty_env, None, Some("2GiB")).unwrap(),
            1_100_000_000
        );
        let no_env = Environment::from_process([]);
        assert_eq!(
            resolve_database_size_max(&no_env, None, Some("2GiB")).unwrap(),
            2_147_483_648
        );
        assert_eq!(
            resolve_database_size_max(&no_env, None, None).unwrap(),
            zdirstat::index::DEFAULT_DATABASE_SIZE_MAX
        );
    }
}
