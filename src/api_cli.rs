use std::{
    ffi::OsString,
    fs, io,
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use clap_builder::{
    Arg, ArgAction, ArgMatches, Command,
    builder::{OsStringValueParser, PathBufValueParser},
};
use tokio::runtime::{Builder, Runtime};
use zeroize::Zeroizing;

use zdirstat::{
    api::{
        self, Api, Client, ClientOverrides, ListenerConfig, RefreshPhase, RefreshReply,
        StreamEvent, TlsFiles, TlsPassword, WriterLease,
    },
    config::Config,
    daemon::{RefreshHandle, Runtime as WatchRuntime, Settings as WatchSettings},
    index::{Index, Revision},
    snapshot::Snapshot,
    tui::FrameError,
};

const PASSWORD: &str = "tls-key-password";
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_SCAN_IDLE: Duration = Duration::from_secs(60);

pub(super) fn command() -> Command {
    Command::new("server")
        .about("Serve committed index snapshots and updates in the foreground")
        .arg(crate::ntfs_flag(true))
        .args([
            Arg::new("address")
                .long("address")
                .value_name("IPV4")
                .value_parser(clap_builder::value_parser!(Ipv4Addr))
                .help("IPv4 listen address [default: 127.0.0.1]"),
            Arg::new("address6")
                .long("address6")
                .value_name("IPV6")
                .value_parser(clap_builder::value_parser!(Ipv6Addr))
                .help("IPv6 listen address [default: ::1, if available]"),
            Arg::new("port")
                .long("port")
                .value_name("PORT")
                .value_parser(clap_builder::value_parser!(u16))
                .help("Port for both addresses [default: 8118; 0 assigns a port]"),
            path_arg("tls-cert")
                .requires("tls-key")
                .help("PEM certificate chain for HTTPS and WSS"),
            path_arg("tls-key")
                .requires("tls-cert")
                .help("PEM private key"),
            Arg::new(PASSWORD)
                .long(PASSWORD)
                .value_name("SECRET")
                .value_parser(OsStringValueParser::new())
                .requires("tls-key")
                .conflicts_with("tls-key-password-file")
                .help("Unlock an encrypted PKCS#8 key; use the file option for unattended startup"),
            path_arg("tls-key-password-file")
                .requires("tls-key")
                .help("File containing the encrypted private key's password"),
            path_arg("token-file").help("Require the bearer token from this file"),
            path_arg("data-dir").help("Directory containing service state and the writer lock"),
            path_arg("index-file")
                .help("Use this index database instead of DATA-DIR/index.sqlite3"),
            Arg::new("index")
                .long("index")
                .action(ArgAction::SetTrue)
                .help("Run the indexer with the server"),
            path_arg("root").action(ArgAction::Append).help(
                "Directory clients may refresh (repeatable; defaults to the filesystem root when elevated, otherwise home)",
            ),
        ])
}

fn path_arg(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("PATH")
        .value_parser(PathBufValueParser::new())
}

pub(super) fn indexed_args() -> [Arg; 6] {
    [
        Arg::new("indexed")
            .long("indexed")
            .value_name("true|false")
            .value_parser(clap_builder::value_parser!(bool))
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("true")
            .conflicts_with("volumes")
            .help("Use existing indexed data without refreshing; false forces an in-process scan"),
        Arg::new("server")
            .long("server")
            .value_name("HOST_OR_URL")
            .conflicts_with_all(["endpoint", "index-file", "volumes"])
            .help("Use the index server at this host or HTTP(S) origin"),
        Arg::new("endpoint")
            .long("endpoint")
            .value_name("URL")
            .conflicts_with("index-file")
            .help("Indexed API origin [default: http://127.0.0.1:8118]"),
        path_arg("api-token-file")
            .conflicts_with("index-file")
            .help("Bearer token for the indexed API"),
        path_arg("api-ca-file")
            .conflicts_with("index-file")
            .help("Trusted PEM CA certificates for the indexed API"),
        path_arg("api-config")
            .conflicts_with("index-file")
            .help("Explicit TOML file for API connection settings"),
    ]
}

/// Clap's diagnostics can quote argument values, including on an unrelated
/// invalid argument. Remove the password before either parse.
pub(super) fn redact_password(args: &mut [OsString]) -> Option<Zeroizing<Vec<u8>>> {
    let mut password = None;
    let mut index = 1;
    while let Some(argument) = args.get(index) {
        let bytes = argument.as_encoded_bytes();
        if bytes == b"--" {
            break;
        }
        if let Some(secret) = bytes.strip_prefix(b"--tls-key-password=") {
            password = Some(Zeroizing::new(secret.to_vec()));
            args[index] = "--tls-key-password=REDACTED".into();
        } else if bytes == b"--tls-key-password"
            && let Some(secret) = args.get_mut(index + 1)
        {
            password = Some(Zeroizing::new(secret.as_encoded_bytes().to_vec()));
            *secret = "REDACTED".into();
            index += 1;
        }
        index += 1;
    }
    password
}

pub(super) fn server(
    matches: &ArgMatches,
    password: Option<Zeroizing<Vec<u8>>>,
) -> Result<(), FrameError> {
    let roots = match matches.get_many::<PathBuf>("root") {
        Some(roots) => roots
            .map(PathBuf::as_path)
            .map(crate::local_input::resolve_directory)
            .collect::<Result<Vec<_>, _>>()?,
        None => vec![crate::local_input::resolve_directory(
            &crate::index_cli::default_root()?,
        )?],
    };
    let data_dir = match matches.get_one::<PathBuf>("data-dir") {
        Some(path) => crate::local_input::expand_home(path)?,
        None => crate::index_cli::default_data_dir()?,
    };
    let listener = ListenerConfig {
        ipv4: matches.get_one("address").copied(),
        ipv6: matches.get_one("address6").copied(),
        port: matches
            .get_one("port")
            .copied()
            .unwrap_or(api::DEFAULT_PORT),
        tls: matches.get_one::<PathBuf>("tls-cert").map(|cert| TlsFiles {
            cert: cert.clone(),
            key: matches
                .get_one::<PathBuf>("tls-key")
                .expect("TLS key paired with cert")
                .clone(),
            password: password.map(TlsPassword::Inline).or_else(|| {
                matches
                    .get_one::<PathBuf>("tls-key-password-file")
                    .cloned()
                    .map(TlsPassword::File)
            }),
        }),
        token_file: matches.get_one::<PathBuf>("token-file").cloned(),
    };

    let database = matches
        .get_one::<PathBuf>("index-file")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?
        .unwrap_or_else(|| data_dir.join("index.sqlite3"));
    let runs_indexer = matches.get_flag("index");
    let (lease, database) = if runs_indexer {
        let (lease, path) = WriterLease::acquire_for_index(&data_dir, &database)?;
        (Some(lease), path)
    } else {
        (None, database)
    };
    let index = if runs_indexer {
        Index::open(&database)?
    } else {
        Index::open_existing(&database).map_err(|error| {
            format!("cannot open existing index {database:?}: {error}. Start an indexer or pass --index.")
        })?
    };
    let start_revision = index.read()?.watermark();
    let refresh = runs_indexer
        .then(|| RefreshHandle::new_on_demand(roots.clone()))
        .transpose()?;
    let bridge = if runs_indexer {
        None
    } else {
        let roots_index = index.clone();
        Some(api::bridge::proxy::channel_dynamic(move || {
            roots_index
                .read()
                .and_then(|read| read.roots())
                .unwrap_or_default()
        }))
    };
    let refresh_api: Arc<dyn api::Refresh> = match &refresh {
        Some(handle) => Arc::new(crate::daemon_cli::ManagedRefresh(handle.clone())),
        None => bridge.as_ref().expect("standalone bridge").0.clone(),
    };
    let api = Api::new(index.clone(), refresh_api)?;
    runtime()?.block_on(async {
        let bound = listener.bind(api.clone()).await?;
        let mut interrupt = interrupt_signal()?;
        let bridge_thread = bridge.map(|(_, commands)| {
            let bridge_api = api.clone();
            let bridge_index = index.clone();
            let disconnect_api = api.clone();
            let active = Arc::new(std::sync::Mutex::new(None));
            let disconnect_active = active.clone();
            let bridge_database = database.clone();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let thread = thread::spawn(move || {
                let Ok(runtime) = Builder::new_current_thread().enable_all().build() else { return; };
                runtime.block_on(async move {
                    tokio::select! {
                        _ = stopped => {},
                        _ = api::bridge::proxy::supervise(bridge_database, commands, move |event| {
                            use zdirstat::daemon::Preview;
                            match event {
                                StreamEvent::Progress { roots } => for progress in roots { bridge_api.progress(progress); },
                                StreamEvent::Preview { generation, base, root, snapshot, paged, problem, .. } => {
                                    let current = bridge_index.read().map(|read| read.watermark());
                                    if current.ok() != Some(base) { return; }
                                    if let Some(descriptor) = paged {
                                        if bridge_api.remote_paged_preview(descriptor).is_ok() {
                                            *active.lock().expect("preview lock") = Some(generation);
                                        } else {
                                            bridge_api.preview(Preview::Clear { generation });
                                            let mut current = active.lock().expect("preview lock");
                                            if *current == Some(generation) { *current = None; }
                                        }
                                    } else if let Some(snapshot) = snapshot {
                                        let Ok(snapshot) = snapshot.into_snapshot() else { return; };
                                        if snapshot.root().path != root { return; }
                                        *active.lock().expect("preview lock") = Some(generation);
                                        bridge_api.preview(Preview::Snapshot { generation, base, root, snapshot });
                                    } else if let Some(message) = problem {
                                        *active.lock().expect("preview lock") = Some(generation);
                                        bridge_api.preview(Preview::Failed { generation, base, root, message });
                                    } else {
                                        bridge_api.preview(Preview::Clear { generation });
                                        let mut current = active.lock().expect("preview lock");
                                        if *current == Some(generation) { *current = None; }
                                    }
                                }
                                _ => {}
                            }
                        }, move || {
                            if let Some(generation) = disconnect_active.lock().expect("preview lock").take() {
                                disconnect_api.preview(zdirstat::daemon::Preview::Clear { generation });
                            }
                        }) => {}
                    }
                });
            });
            (stop, thread)
        });
        let commit_api = api.clone();
        let progress_api = api.clone();
        let preview_api = api.clone();
        let worker = if let Some(refresh) = refresh {
            let settings = WatchSettings {
                roots,
                ntfs_mft: matches
                    .get_one::<String>("scan-method")
                    .is_some_and(|v| v == "mft"),
                state_directory: Some(dunce::canonicalize(&data_dir)?),
                index_file: Some(database.clone()),
                ..WatchSettings::default()
            };
            Some(WatchRuntime::start_revisions_with_preview(
                index.clone(),
                settings,
                refresh,
                move |revisions| Ok(commit_api.publish_revisions(revisions)?),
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
                    progress_api.progress(api::Progress {
                        root: progress.root,
                        phase,
                        observed: progress.observed,
                        issues: progress.issues,
                        message: progress.error,
                    });
                },
                move |preview| preview_api.preview(preview),
            )?)
        } else {
            None
        };
        let publisher = if runs_indexer {
            None
        } else {
            let api = api.clone();
            Some(tokio::spawn(async move {
                let mut cursor = start_revision;
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let watermark = match index.read() {
                        Ok(read) => read.watermark(),
                        Err(error) => {
                            eprintln!("zdirstat index follow: {error}");
                            continue;
                        }
                    };
                    let end = cursor.0.saturating_add(64).min(watermark.0);
                    if end > cursor.0 {
                        let revisions: Vec<_> = ((cursor.0 + 1)..=end).map(Revision).collect();
                        if let Err(error) = api.publish_revisions(&revisions) {
                            eprintln!("zdirstat index follow: {error}");
                            break;
                        }
                        cursor = Revision(end);
                    }
                }
            }))
        };
        for address in bound.addresses() {
            println!("zdirstat API listening at {}://{address}", bound.scheme());
        }
        let result = bound.serve(async move { interrupt.wait().await }).await;
        if let Some(publisher) = publisher {
            publisher.abort();
        }
        if let Some((stop, thread)) = bridge_thread {
            let _ = stop.send(());
            let _ = thread.join();
        }
        drop(worker);
        drop(lease);
        Ok(result?)
    })
}

pub(super) struct Interrupt {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
}

pub(super) fn interrupt_signal() -> io::Result<Interrupt> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Interrupt {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }
    #[cfg(windows)]
    Ok(Interrupt {
        interrupt: tokio::signal::windows::ctrl_c()?,
    })
}

impl Interrupt {
    pub(super) async fn wait(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(windows)]
        self.interrupt.recv().await;
    }
}

pub(super) fn runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

/// Probe the configured service without delaying local scans indefinitely.
pub(super) fn service_is_live(config: &Config, args: &ArgMatches, requested: &Path) -> bool {
    let Ok(client) = client(config, args) else {
        return false;
    };
    let Ok(root) = crate::local_input::expand_home(requested).and_then(std::path::absolute) else {
        return false;
    };
    let canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let Ok(runtime) = runtime() else {
        return false;
    };
    runtime.block_on(async {
        match tokio::time::timeout(Duration::from_millis(750), client.status()).await {
            Ok(Ok(status)) => service_covers_path(&status, &root, &canonical),
            _ => false,
        }
    })
}

fn service_covers_path(status: &api::Status, requested: &Path, canonical: &Path) -> bool {
    status.roots.iter().any(|entry| {
        entry.configured != Some(false)
            && (dunce::simplified(requested).starts_with(dunce::simplified(&entry.root))
                || dunce::simplified(canonical).starts_with(dunce::simplified(&entry.root)))
    })
}

#[cfg(test)]
fn status_is_live(client: &Client) -> bool {
    let Ok(runtime) = runtime() else {
        return false;
    };
    runtime.block_on(async {
        matches!(
            tokio::time::timeout(Duration::from_millis(750), client.status()).await,
            Ok(Ok(_))
        )
    })
}

pub(super) fn open(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<(Snapshot, Option<CatchUp>), FrameError> {
    let (tracker, _animation) = loading(args, zdirstat::loading::LoadingKind::RemoteIndex);
    let client = client(config, args)?;
    let path = crate::local_input::expand_home(requested)?;
    let mut root = std::path::absolute(&path)?;
    let canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let runtime = runtime()?;
    let cached = runtime
        .block_on(async {
            match client.snapshot(&root).await {
                Err(api::Error::Response { status, code, .. })
                    if canonical != root && (status == 404 || code == "invalid_request") =>
                {
                    root = canonical;
                    client.snapshot(&root).await
                }
                result => result,
            }
        })
        .map_err(|error| connect_error(&client, error))?;
    if let Some(snapshot) = cached.snapshot {
        let snapshot = snapshot.into_snapshot()?;
        let catch_up = match CatchUp::start(client, root) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("zdirstat cannot start indexed catch-up: {error}");
                None
            }
        };
        return Ok((snapshot, catch_up));
    }

    let snapshot = runtime.block_on(async {
        match client
            .refresh(&root)
            .await
            .map_err(|error| connect_error(&client, error))?
        {
            RefreshReply::Busy => {
                return Err(format!(
                    "indexed refresh queue is full for {root:?}; retry later"
                ));
            }
            RefreshReply::Fresh => {
                let current = client
                    .snapshot(&root)
                    .await
                    .map_err(|error| connect_error(&client, error))?;
                if let Some(snapshot) = current.snapshot {
                    return snapshot.into_snapshot().map_err(|error| error.to_string());
                }
                return Err(format!(
                    "API reported a fresh root without a committed snapshot for {root:?}"
                ));
            }
            _ => {}
        }
        first_snapshot(
            &client,
            &root,
            cached.watermark,
            FIRST_SCAN_IDLE,
            Some(&tracker),
        )
        .await
    })?;
    Ok((snapshot, None))
}

/// Resolve a live server root and wait for its first committed revision without
/// materializing its entries. Existing roots keep the usual background refresh.
pub(super) fn open_live_paged(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<(Client, Option<PathBuf>), FrameError> {
    let (tracker, _animation) = loading(args, zdirstat::loading::LoadingKind::RemoteIndex);
    let client = client(config, args)?;
    let requested = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let canonical = fs::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
    let runtime = runtime()?;
    let status = runtime
        .block_on(client.status())
        .map_err(|error| connect_error(&client, error))?;
    let source = status
        .roots
        .iter()
        .filter(|item| {
            [requested.as_path(), canonical.as_path()]
                .into_iter()
                .any(|path| dunce::simplified(path).starts_with(dunce::simplified(&item.root)))
        })
        .max_by_key(|item| item.root.components().count())
        .ok_or("requested path is outside the server's indexed roots")?;
    let root = source.root.clone();
    if source.revision != Revision(0) {
        // The caller starts catch-up after staging the pinned revision, so a
        // refresh cannot invalidate its own page stream while it is loading.
        return Ok((client, Some(root)));
    }
    runtime.block_on(async {
        match client
            .refresh(&root)
            .await
            .map_err(|error| connect_error(&client, error))?
        {
            RefreshReply::Busy => {
                return Err(format!(
                    "indexed refresh queue is full for {root:?}; retry later"
                ));
            }
            RefreshReply::Fresh | RefreshReply::Queued | RefreshReply::AlreadyPending => {}
        }
        first_indexed_revision(&client, &root, status.watermark, FIRST_SCAN_IDLE, &tracker).await
    })?;
    Ok((client, None))
}

async fn first_indexed_revision(
    client: &Client,
    root: &Path,
    mut after: Revision,
    idle_timeout: Duration,
    tracker: &zdirstat::loading::LoadingTracker,
) -> Result<(), String> {
    use tokio::time::{Instant, sleep_until, timeout_at};
    let expired = || format!("timed out waiting for the first committed scan of {root:?}");
    let mut deadline = Instant::now() + idle_timeout;
    let mut last_progress = None;
    loop {
        let status = timeout_at(deadline, client.status())
            .await
            .map_err(|_| expired())?
            .map_err(|error| connect_error(client, error))?;
        if status
            .roots
            .iter()
            .any(|item| item.root == root && item.revision != Revision(0))
        {
            return Ok(());
        }
        after = after.max(status.watermark);
        match timeout_at(deadline, client.subscribe(after))
            .await
            .map_err(|_| expired())?
        {
            Ok(mut stream) => loop {
                match timeout_at(deadline, stream.recv())
                    .await
                    .map_err(|_| expired())?
                {
                    Ok(StreamEvent::Progress { roots }) => {
                        if let Some(progress) = roots.into_iter().find(|item| item.root == root) {
                            if progress.phase == RefreshPhase::Failed {
                                return Err(format!(
                                    "indexed refresh failed for {root:?}: {}",
                                    progress.message.as_deref().unwrap_or("see daemon logs")
                                ));
                            }
                            if matches!(
                                progress.phase,
                                RefreshPhase::Scanning | RefreshPhase::Committing
                            ) && last_progress.as_ref() != Some(&progress)
                            {
                                deadline = Instant::now() + idle_timeout;
                                tracker.update(
                                    zdirstat::loading::LoadingKind::RemoteIndex,
                                    progress.observed,
                                    None,
                                );
                                last_progress = Some(progress);
                            }
                        }
                    }
                    Ok(StreamEvent::Commit { commit })
                        if commit.roots.iter().any(|delta| delta.root == root) =>
                    {
                        break;
                    }
                    Ok(StreamEvent::Resnapshot { .. }) => break,
                    Ok(_) => {}
                    Err(error) if retryable(&error) => break,
                    Err(error) => return Err(connect_error(client, error)),
                }
            },
            Err(error) if retryable(&error) => {}
            Err(error) => return Err(connect_error(client, error)),
        }
        sleep_until((Instant::now() + Duration::from_millis(100)).min(deadline)).await;
        if Instant::now() >= deadline {
            return Err(expired());
        }
    }
}

pub(super) struct CatchUp {
    worker: thread::JoinHandle<Result<RefreshReply, String>>,
    root: PathBuf,
}

impl CatchUp {
    pub(super) fn start(client: Client, root: PathBuf) -> io::Result<Self> {
        let requested = root.clone();
        let worker = thread::Builder::new()
            .name("zdirstat-catch-up".into())
            .spawn(move || {
                let runtime = runtime().map_err(|error| error.to_string())?;
                runtime.block_on(async {
                    tokio::time::timeout(CATCH_UP_TIMEOUT, client.refresh(&requested))
                        .await
                        .map_err(|_| "timed out waiting for refresh admission".to_owned())?
                        .map_err(|error| error.to_string())
                })
            })?;
        Ok(Self { worker, root })
    }

    pub(super) fn finish(self) {
        let Self { worker, root } = self;
        match worker.join() {
            Ok(Ok(RefreshReply::Busy)) => {
                eprintln!("zdirstat indexed refresh is busy for {root:?}")
            }
            Ok(Err(error)) => eprintln!("zdirstat indexed refresh for {root:?}: {error}"),
            Err(_) => eprintln!("zdirstat indexed refresh worker failed for {root:?}"),
            _ => {}
        }
    }
}

pub(super) fn client(config: &Config, args: &ArgMatches) -> Result<Client, FrameError> {
    config.api_client(
        ClientOverrides {
            endpoint: args.get_one::<String>("endpoint").cloned().or_else(|| {
                args.get_one::<String>("server")
                    .map(|server| server_endpoint(server))
            }),
            token_file: args.get_one::<PathBuf>("api-token-file").cloned(),
            ca_file: args.get_one::<PathBuf>("api-ca-file").cloned(),
        },
        args.get_one::<PathBuf>("api-config").map(PathBuf::as_path),
    )
}

fn server_endpoint(server: &str) -> String {
    if server.contains("://") {
        return server.to_owned();
    }
    let (authority, local) = if let Ok(ip) = server.parse::<std::net::IpAddr>() {
        let authority = match ip {
            std::net::IpAddr::V4(_) => format!("{ip}:{}", api::DEFAULT_PORT),
            std::net::IpAddr::V6(_) => format!("[{ip}]:{}", api::DEFAULT_PORT),
        };
        (authority, ip.is_loopback())
    } else if let Ok(address) = server.parse::<std::net::SocketAddr>() {
        (server.to_owned(), address.ip().is_loopback())
    } else {
        let local = server.eq_ignore_ascii_case("localhost")
            || server.to_ascii_lowercase().starts_with("localhost:");
        let authority = if server.contains(':') {
            server.to_owned()
        } else {
            format!("{server}:{}", api::DEFAULT_PORT)
        };
        (authority, local)
    };
    format!("{}://{}", if local { "http" } else { "https" }, authority)
}

/// Fetch only the committed snapshot; never request scan admission or catch-up.
pub(super) fn open_existing(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    use zdirstat::loading::SnapshotSource;
    let (tracker, _animation) = loading(args, zdirstat::loading::LoadingKind::RemoteIndex);
    let client = client(config, args)?;
    let path = crate::local_input::expand_home(requested)?;
    let root = std::path::absolute(path)?;
    let canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let mut source = api::source::RemoteIndexSource {
        client: client.clone(),
        requested: root,
        canonical,
    };
    source.load(tracker.as_ref(), &mut |_| std::ops::ControlFlow::Continue(()))
        .map_err(|error| format!("indexed API {}: {error}. Start the service or foreground server and check the endpoint and TLS settings", client.endpoint()).into())
}

pub(super) fn local_database(args: &ArgMatches) -> Result<PathBuf, FrameError> {
    if let Some(path) = args.get_one::<PathBuf>("index-file") {
        return Ok(crate::local_input::expand_home(path)?);
    }
    Ok(crate::index_cli::default_data_dir()?.join("index.sqlite3"))
}

fn require_refreshed_entries(snapshot: Snapshot) -> Result<Snapshot, FrameError> {
    if snapshot.entries().any(|entry| entry.stale) {
        return Err("refresh retained stale entries; a refreshed-only view is unavailable".into());
    }
    Ok(snapshot)
}

/// Resolve a committed server directory without requesting a refresh or a snapshot.
pub(super) fn resolve_remote_directory(
    client: &Client,
    requested: &Path,
) -> Result<api::LocalDirectory, FrameError> {
    let requested = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let canonical = fs::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
    let runtime = runtime()?;
    runtime.block_on(async {
        let status = client.status().await?;
        let mut roots = status.roots;
        roots.sort_by_key(|root| std::cmp::Reverse(root.root.components().count()));
        for root in roots {
            if root.revision == Revision(0) {
                continue;
            }
            for path in [&requested, &canonical] {
                if !dunce::simplified(path).starts_with(dunce::simplified(&root.root)) {
                    continue;
                }
                let query = |path: &Path| api::RootQueryRequest {
                    root: root.root.clone(),
                    revision: root.revision,
                    query: api::Query::ByPath {
                        path: path.to_owned(),
                    },
                };
                let response = client.root_query(&query(path)).await?;
                if response.watermark < status.watermark || response.entries.len() > 1 {
                    return Err("indexed directory lookup returned an inconsistent result".into());
                }
                if let Some(directory) = response.entries.into_iter().next() {
                    if directory.entry.kind != zdirstat::snapshot::EntryKind::Directory {
                        return Err("indexed path is not a directory".into());
                    }
                    let actual = dunce::simplified(&directory.entry.path);
                    if !actual.starts_with(dunce::simplified(&root.root))
                        || (actual != dunce::simplified(&requested)
                            && actual != dunce::simplified(&canonical))
                    {
                        return Err("indexed directory lookup returned a different path".into());
                    }
                    let source = client.root_query(&query(&root.root)).await?;
                    if source.watermark < response.watermark || source.entries.len() != 1 {
                        return Err("indexed source root is missing or changed".into());
                    }
                    let revision = source.watermark;
                    let source = source.entries.into_iter().next().expect("one source").entry;
                    if source.path != root.root || source.parent.is_some() {
                        return Err("indexed source root is inconsistent".into());
                    }
                    return Ok(api::LocalDirectory {
                        source,
                        directory: directory.entry,
                        revision,
                        require_exact_revision: false,
                    });
                }
                if requested == canonical {
                    break;
                }
            }
        }
        Err("path is not present in the server index".into())
    })
}

/// Find the configured, not-yet-indexed source containing a requested path.
pub(super) fn unindexed_remote_source(
    client: &Client,
    requested: &Path,
) -> Result<Option<(PathBuf, PathBuf)>, FrameError> {
    let requested = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let canonical = fs::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
    let status = runtime()?.block_on(client.status())?;
    let source = status
        .roots
        .into_iter()
        .filter(|entry| entry.configured != Some(false) && entry.revision == Revision(0))
        .filter_map(|entry| {
            let desired = [&requested, &canonical]
                .into_iter()
                .find(|path| dunce::simplified(path).starts_with(dunce::simplified(&entry.root)))?;
            Some((entry.root, desired.clone()))
        })
        .max_by_key(|(root, _)| root.components().count());
    Ok(source)
}

/// Scan and commit under the same writer lease used by the local service.
pub(super) fn open_local_refreshed(
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    let (lease, database, root) = refresh_local_index(args, requested)?;
    let index = Index::open(&database)?;
    let snapshot = index
        .read()?
        .snapshot(&root)?
        .ok_or("refresh produced no committed snapshot")?;
    drop(lease);
    require_refreshed_entries(snapshot)
}

/// Refresh locally and retain the writer lease while the caller consumes the result.
pub(super) fn refresh_local_index(
    args: &ArgMatches,
    requested: &Path,
) -> Result<(WriterLease, PathBuf, PathBuf), FrameError> {
    let root = crate::local_input::resolve_directory(requested)?;
    let database = local_database(args)?;
    let parent = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (lease, database) = WriterLease::acquire_for_index(parent, &database)?;
    let index = Index::open(&database)?;
    let unicode = args
        .get_one::<String>("glyphs")
        .is_none_or(|glyphs| glyphs != "ascii");
    let mut progress = crate::local_input::ScanProgress::new(true, unicode);
    let ntfs_mft = args
        .get_one::<String>("scan-method")
        .is_some_and(|value| value == "mft");
    let update = index.scan_with_method(&root, ntfs_mft, |event| {
        progress.observe(&event);
        std::ops::ControlFlow::Continue(())
    })?;
    index.commit_revision(&[update])?;
    Ok((lease, database, root))
}

pub(super) fn open_server_refreshed(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    let (client, root, watermark) = refresh_server_index(config, args, requested)?;
    let response = runtime()?.block_on(client.snapshot(&root))?;
    if response.watermark < watermark {
        return Err("server returned a snapshot older than the completed refresh".into());
    }
    let snapshot = response
        .snapshot
        .ok_or("completed refresh has no committed snapshot")?
        .into_snapshot()?;
    if dunce::simplified(&snapshot.root().path) != dunce::simplified(&root) {
        return Err("completed refresh returned a different root".into());
    }
    require_refreshed_entries(snapshot)
}

/// Wait for the ticketed server refresh without loading the committed tree.
pub(super) fn refresh_server_index(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<(Client, PathBuf, zdirstat::index::Revision), FrameError> {
    let root = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let canonical = fs::canonicalize(&root).unwrap_or(root);
    let client = client(config, args)?;
    let tracker = Arc::new(zdirstat::loading::LoadingTracker::new(
        zdirstat::loading::LoadingKind::RemoteIndex,
    ));
    let unicode = args
        .get_one::<String>("glyphs")
        .is_none_or(|glyphs| glyphs != "ascii");
    let _animation = zdirstat::loading::TerminalLoading::start(tracker.clone(), true, unicode);
    let current_preview = Arc::new(std::sync::Mutex::new(None::<api::ScanPreviewDescriptor>));
    let preview_reader = Arc::new(tokio::sync::Semaphore::new(1));
    let (root, watermark) = runtime()?
        .block_on(api::stream_forced_refresh_indexed(
            &client,
            &canonical,
            |update| match update {
                api::ForcedRefreshUpdate::Preview(snapshot) => {
                    *current_preview.lock().expect("preview progress lock") = None;
                    let files = snapshot
                        .entries()
                        .filter(|entry| entry.kind == zdirstat::snapshot::EntryKind::File)
                        .count();
                    tracker.update(
                        zdirstat::loading::LoadingKind::RemoteIndex,
                        files as u64,
                        None,
                    );
                }
                api::ForcedRefreshUpdate::Clear => {
                    *current_preview.lock().expect("preview progress lock") = None;
                    tracker.reset();
                }
                api::ForcedRefreshUpdate::Paged(descriptor) => {
                    *current_preview.lock().expect("preview progress lock") =
                        Some(descriptor.clone());
                    if let Ok(permit) = preview_reader.clone().try_acquire_owned() {
                        let client = client.clone();
                        let tracker = tracker.clone();
                        let current = current_preview.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let request = api::ScanPreviewPageRequest {
                                preview: descriptor.clone(),
                                directory: None,
                                after: None,
                                before: None,
                                limit: 1,
                            };
                            if let Ok(page) = client.scan_preview_page(&request).await {
                                let current = current.lock().expect("preview progress lock");
                                if current.as_ref() == Some(&descriptor)
                                    && page.preview == descriptor
                                {
                                    tracker.update(
                                        zdirstat::loading::LoadingKind::RemoteIndex,
                                        page.page.directory.entry.descendants.files,
                                        None,
                                    );
                                }
                            }
                        });
                    }
                }
                api::ForcedRefreshUpdate::Problem(_) => {
                    *current_preview.lock().expect("preview progress lock") = None;
                    tracker.reset();
                }
            },
        ))
        .map_err(|error| format!("indexed API {}: {error}", client.endpoint()))?;
    Ok((client, root, watermark))
}

pub(super) fn open_local_existing(
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    use zdirstat::loading::{LoadingKind, SnapshotSource};
    let database = local_database(args)?;
    let root = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let (tracker, _animation) = loading(args, LoadingKind::LocalIndex);
    let mut source = zdirstat::index::source::LocalIndexSource {
        database,
        requested: root,
    };
    source.load(tracker.as_ref(), &mut |_| {
        std::ops::ControlFlow::Continue(())
    })
}

fn loading(
    args: &ArgMatches,
    kind: zdirstat::loading::LoadingKind,
) -> (
    Arc<zdirstat::loading::LoadingTracker>,
    zdirstat::loading::TerminalLoading,
) {
    let tracker = Arc::new(zdirstat::loading::LoadingTracker::new(kind));
    let unicode = args
        .get_one::<String>("glyphs")
        .is_none_or(|glyphs| glyphs != "ascii");
    let animation = zdirstat::loading::TerminalLoading::start(tracker.clone(), true, unicode);
    (tracker, animation)
}

fn connect_error(client: &Client, error: api::Error) -> String {
    match error {
        api::Error::Transport(_)
        | api::Error::Timeout
        | api::Error::Disconnected
        | api::Error::Protocol(_) => {
            format!(
                "indexed API {}: {error}. Start zdirstat server or your installed zdirstat daemon and check the endpoint and TLS settings",
                client.endpoint()
            )
        }
        _ => format!("indexed API {}: {error}", client.endpoint()),
    }
}

async fn first_snapshot(
    client: &Client,
    root: &Path,
    mut after: Revision,
    idle_timeout: Duration,
    tracker: Option<&zdirstat::loading::LoadingTracker>,
) -> Result<Snapshot, String> {
    use tokio::time::{Instant, sleep_until, timeout_at};

    let expired = || format!("timed out waiting for the first committed scan of {root:?}");
    let mut deadline = Instant::now() + idle_timeout;
    let mut last_progress = None;
    loop {
        match timeout_at(deadline, client.subscribe(after))
            .await
            .map_err(|_| expired())?
        {
            Ok(mut stream) => loop {
                match timeout_at(deadline, stream.recv())
                    .await
                    .map_err(|_| expired())?
                {
                    Ok(StreamEvent::Progress { roots }) => {
                        if let Some(progress) =
                            roots.into_iter().find(|progress| progress.root == root)
                        {
                            if progress.phase == RefreshPhase::Failed {
                                return Err(format!(
                                    "indexed refresh failed for {root:?}: {}",
                                    progress.message.as_deref().unwrap_or("see daemon logs")
                                ));
                            }
                            if matches!(
                                progress.phase,
                                RefreshPhase::Scanning | RefreshPhase::Committing
                            ) && last_progress.as_ref() != Some(&progress)
                            {
                                deadline = Instant::now() + idle_timeout;
                                if let Some(tracker) = tracker {
                                    tracker.update(
                                        zdirstat::loading::LoadingKind::RemoteIndex,
                                        progress.observed,
                                        None,
                                    );
                                }
                                last_progress = Some(progress);
                            }
                        }
                    }
                    Ok(StreamEvent::Commit { commit })
                        if commit.roots.iter().any(|delta| delta.root == root) =>
                    {
                        break;
                    }
                    Ok(StreamEvent::Resnapshot { .. }) => break,
                    Ok(_) => {}
                    Err(error) if retryable(&error) => break,
                    Err(error) => return Err(connect_error(client, error)),
                }
            },
            Err(error) if retryable(&error) => {}
            Err(error) => return Err(connect_error(client, error)),
        }
        match timeout_at(deadline, client.snapshot(root))
            .await
            .map_err(|_| expired())?
        {
            Ok(latest) => {
                if let Some(snapshot) = latest.snapshot {
                    return snapshot.into_snapshot().map_err(|error| error.to_string());
                }
                after = latest.watermark;
            }
            Err(error) if retryable(&error) => {}
            Err(error) => return Err(connect_error(client, error)),
        }
        sleep_until((Instant::now() + Duration::from_millis(100)).min(deadline)).await;
        if Instant::now() >= deadline {
            return Err(expired());
        }
    }
}

fn retryable(error: &api::Error) -> bool {
    match error {
        api::Error::Disconnected | api::Error::Timeout | api::Error::UnexpectedRevision { .. } => {
            true
        }
        api::Error::Transport(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::TimedOut
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{WebSocketUpgrade, ws::Message},
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use zdirstat::api::{Progress, SnapshotResponse};

    #[tokio::test]
    async fn repeated_disconnects_and_repeated_progress_do_not_extend_first_scan_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let repeated = serde_json::to_string(&StreamEvent::Progress {
            roots: vec![Progress {
                root: root.clone(),
                phase: RefreshPhase::Scanning,
                observed: 3,
                issues: 0,
                message: None,
            }],
        })
        .unwrap();
        let routes = Router::new()
            .route(
                "/v1/snapshot",
                post(|| async {
                    Json(SnapshotResponse {
                        watermark: Revision(0),
                        snapshot: None,
                    })
                }),
            )
            .route(
                "/v1/stream",
                get({
                    let connections = connections.clone();
                    move |ws: WebSocketUpgrade| async move {
                        ws.on_upgrade(move |mut socket| async move {
                            connections.fetch_add(1, Ordering::Relaxed);
                            let _ = socket.send(Message::Text(repeated.into())).await;
                            // Exercise abrupt transport closure rather than a graceful close frame.
                        })
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            first_snapshot(&client, &root, Revision(0), Duration::from_secs(1), None),
        )
        .await
        .expect("the idle deadline survives reconnects")
        .unwrap_err();
        assert!(
            result.contains("timed out waiting for the first committed scan"),
            "{result}"
        );
        assert!(connections.load(Ordering::Relaxed) > 1);
        server.abort();
    }
}

#[cfg(test)]
mod automatic_service_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[test]
    fn unindexed_source_selects_containing_configured_root() {
        struct Root(PathBuf);
        impl api::Refresh for Root {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                api::RefreshReply::Busy
            }
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        fs::create_dir_all(root.join("branch")).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let branch = root.join("branch");
        let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index.clone(), Arc::new(Root(root.clone()))).unwrap();
        let client = Client::in_process(api.clone());
        assert_eq!(
            unindexed_remote_source(&client, &branch).unwrap(),
            Some((root.clone(), branch.clone()))
        );
        assert!(
            unindexed_remote_source(&client, &fixture.path().join("elsewhere"))
                .unwrap()
                .is_none()
        );
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let commit = index.commit(&[update]).unwrap().unwrap();
        api.publish(&[commit]).unwrap();
        assert!(unindexed_remote_source(&client, &branch).unwrap().is_none());
    }

    #[test]
    fn service_probe_covers_descendants_but_not_siblings_or_retired_roots() {
        let base = std::env::temp_dir().join("zdirstat-service-scope");
        let root = base.join("root");
        let child = root.join("child");
        let sibling = base.join("root-other");
        let mut status = api::Status {
            pid: 1,
            watermark: Revision(1),
            progress: Vec::new(),
            roots: vec![api::RootStatus {
                root,
                revision: Revision(1),
                configured: Some(true),
                reference_at: None,
            }],
        };
        assert!(service_covers_path(&status, &child, &child));
        assert!(!service_covers_path(&status, &sibling, &sibling));
        status.roots[0].configured = Some(false);
        assert!(!service_covers_path(&status, &child, &child));
    }

    #[test]
    fn remote_existing_directory_resolves_without_refreshing() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("tree");
        std::fs::create_dir_all(root.join("branch")).unwrap();
        std::fs::write(root.join("branch/file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let database = fixture.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let local = api::LocalIndex::open(&database).unwrap();
        let selected = resolve_remote_directory(&local.client(), &root.join("branch")).unwrap();
        assert_eq!(selected.source.path, root);
        assert_eq!(selected.directory.path, root.join("branch"));
        assert_eq!(selected.revision, revision);
        assert_eq!(index.read().unwrap().watermark(), revision);
    }

    #[test]
    fn local_existing_snapshot_does_not_scan_and_refresh_replaces_it() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"old").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let database = temporary.path().join("chosen.sqlite3");
        let index = Index::open(&database).unwrap();
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();
        fs::write(root.join("file"), b"new content").unwrap();
        let args = crate::command()
            .try_get_matches_from([
                std::ffi::OsStr::new("zdirstat"),
                std::ffi::OsStr::new("--indexed"),
                std::ffi::OsStr::new("--index-file"),
                database.as_os_str(),
            ])
            .unwrap();
        let existing = open_local_existing(&args, &root).unwrap();
        let original = existing
            .entries()
            .find(|entry| entry.path == root.join("file"))
            .unwrap();
        assert_eq!(
            original.subtree_bytes.apparent,
            zdirstat::snapshot::Bytes::Known(3)
        );
        let refreshed = open_local_refreshed(&args, &root).unwrap();
        let latest = refreshed
            .entries()
            .find(|entry| entry.path == root.join("file"))
            .unwrap();
        assert_eq!(
            latest.subtree_bytes.apparent,
            zdirstat::snapshot::Bytes::Known(11)
        );
    }

    #[test]
    fn missing_local_index_is_not_created_by_read() {
        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let database = temporary.path().join("missing.sqlite3");
        let args = crate::command()
            .try_get_matches_from([
                std::ffi::OsStr::new("zdirstat"),
                std::ffi::OsStr::new("--indexed"),
                std::ffi::OsStr::new("--index-file"),
                database.as_os_str(),
            ])
            .unwrap();
        assert!(open_local_existing(&args, &root).is_err());
        assert!(!database.exists());
    }

    #[test]
    fn server_host_defaults_to_service_port_and_secure_remote() {
        assert_eq!(server_endpoint("localhost"), "http://localhost:8118");
        assert_eq!(server_endpoint("127.0.0.1"), "http://127.0.0.1:8118");
        assert_eq!(server_endpoint("::1"), "http://[::1]:8118");
        assert_eq!(server_endpoint("example.org"), "https://example.org:8118");
        assert_eq!(
            server_endpoint("https://example.org:9999"),
            "https://example.org:9999"
        );
    }

    #[test]
    fn probe_requires_a_valid_service_status() {
        for (body, expected) in [
            (r#"{"pid":1,"watermark":0,"roots":[],"progress":[]}"#, true),
            (r#"{"not":"zdirstat"}"#, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let worker = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 1024];
                let size = stream.read(&mut request).unwrap();
                assert!(String::from_utf8_lossy(&request[..size]).starts_with("GET /v1/status "));
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            });
            let client = Client::new(&format!("http://{address}"), None, None).unwrap();
            assert_eq!(status_is_live(&client), expected);
            worker.join().unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        assert!(!status_is_live(&client));
    }
}
