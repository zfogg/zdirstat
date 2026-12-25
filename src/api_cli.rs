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
            .help("Read an existing local index, or a service index with --server; false forces an in-process scan"),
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
    let runs_indexer = matches.get_flag("index");
    let observation_rate = if runs_indexer {
        crate::daemon_cli::foreground_observation_rate()?
    } else {
        None
    };
    let requested_roots: Vec<PathBuf> = match matches.get_many::<PathBuf>("root") {
        Some(roots) => roots.cloned().collect(),
        None if runs_indexer => vec![crate::index_cli::default_root()?],
        None => Vec::new(),
    };
    #[cfg(windows)]
    let selections: Vec<_> = requested_roots
        .iter()
        .map(|root| {
            if runs_indexer
                && matches
                    .get_one::<String>("scan-method")
                    .is_some_and(|v| v == "mft")
            {
                crate::local_input::expand_home(root).ok().and_then(|root| {
                    api::direct_supervisor::SelectedDirectRoot::capture(&root).ok()
                })
            } else {
                None
            }
        })
        .collect();
    let roots = requested_roots
        .iter()
        .map(|root| crate::local_input::resolve_directory(root))
        .collect::<Result<Vec<_>, _>>()?;
    if runs_indexer {
        for root in &roots {
            crate::local_input::check_scan_root(root)?;
        }
    }
    let selected_database = matches
        .get_one::<PathBuf>("index-file")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?;
    let explicit_data = matches
        .get_one::<PathBuf>("data-dir")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?;
    let data_dir =
        crate::index_cli::data_dir_for_index(explicit_data, selected_database.as_deref())?;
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

    let database = selected_database.unwrap_or_else(|| data_dir.join("index.sqlite3"));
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
    let wants_direct = runs_indexer
        && matches
            .get_one::<String>("scan-method")
            .is_some_and(|v| v == "mft")
        && cfg!(any(windows, target_os = "linux", target_os = "macos"));
    let internal_paths = if runs_indexer {
        Some(
            zdirstat::daemon::ServiceInternalPaths::register(
                &data_dir,
                &crate::process_log::directory(),
                &database,
                &roots,
            )?
            .ok_or(
                "index state or log directory contains a scan root; choose a separate --data-dir",
            )?,
        )
    } else {
        None
    };
    let classify = wants_direct && internal_paths.is_some();
    let mut candidates = Vec::new();
    let configured = if classify {
        RefreshHandle::new_on_demand(roots.clone())?.roots()
    } else {
        roots.clone()
    };
    let mut walk_roots = Vec::new();
    if classify {
        let read = index.read()?;
        let indexed = read.roots()?;
        for root in &configured {
            match crate::daemon_cli::direct_candidate(root, &indexed, &configured) {
                Some(legacy) => {
                    let legacy = legacy
                        .map(|path| read.root_revision(&path).map(|revision| (path, revision)))
                        .transpose()?;
                    candidates.push((
                        root.clone(),
                        legacy,
                        #[cfg(windows)]
                        crate::daemon_cli::select_configured_root(root, &selections),
                        #[cfg(not(windows))]
                        (),
                    ));
                }
                None => walk_roots.push(root.clone()),
            }
        }
    } else {
        walk_roots.clone_from(&roots);
    }
    #[cfg(windows)]
    drop(selections);
    let refresh = if runs_indexer {
        Some(RefreshHandle::new(walk_roots)?)
    } else {
        None
    };
    let bridge = if runs_indexer {
        None
    } else {
        let roots_index = index.clone();
        Some(api::bridge::proxy::channel_discovered(move || {
            roots_index
                .read()
                .and_then(|read| read.roots())
                .unwrap_or_default()
        }))
    };
    let refresh_api: Arc<dyn api::Refresh> = match &refresh {
        Some(handle) if classify => Arc::new(crate::daemon_cli::ClassifiedRefresh {
            roots: configured,
            walk: crate::daemon_cli::ManagedRefresh(handle.clone()),
        }),
        Some(handle) => Arc::new(crate::daemon_cli::ManagedRefresh(handle.clone())),
        None => bridge.as_ref().expect("standalone bridge").0.clone(),
    };
    let api = Api::new(index.clone(), refresh_api)?;
    runtime()?.block_on(async {
        let bound = listener.bind(api.clone()).await?;
        let mut interrupt = interrupt_signal()?;
        let bridge_thread = bridge.map(|(proxy, commands)| {
            let bridge_api = api.clone();
            let bridge_index = index.clone();
            let disconnect_api = api.clone();
            let active = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
            let disconnect_active = active.clone();
            let progress_roots = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
            let disconnect_progress_roots = progress_roots.clone();
            let bridge_database = database.clone();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let thread = thread::spawn(move || {
                let Ok(runtime) = Builder::new_current_thread().enable_all().build() else { return; };
                runtime.block_on(async move {
                    let direct = tokio::spawn(api::bridge::proxy::supervise_remote_direct(
                        proxy, bridge_database.clone(), bridge_api.clone(),
                    ));
                    tokio::select! {
                        _ = stopped => {},
                        _ = api::bridge::proxy::supervise(bridge_database, commands, move |event| {
                            use zdirstat::daemon::Preview;
                            match event {
                                StreamEvent::Progress { roots } => for progress in roots {
                                    progress_roots.lock().expect("bridge progress lock").insert(progress.root.clone());
                                    bridge_api.bridged_progress(progress);
                                },
                                StreamEvent::Preview { generation, base, root, snapshot, problem, paged, .. } => {
                                    let current = bridge_index.read().map(|read| read.watermark());
                                    if current.ok() != Some(base) { return; }
                                    if let Some(paged) = paged {
                                        active.lock().expect("preview lock").insert(root.clone(), generation);
                                        bridge_api.preview(Preview::RemotePaged { generation, base, root, paged });
                                    } else if let Some(snapshot) = snapshot {
                                        let Ok(snapshot) = snapshot.into_snapshot() else { return; };
                                        if snapshot.root().path != root { return; }
                                        active.lock().expect("preview lock").insert(root.clone(), generation);
                                        bridge_api.preview(Preview::Snapshot { generation, base, root, snapshot });
                                    } else if let Some(message) = problem {
                                        active.lock().expect("preview lock").insert(root.clone(), generation);
                                        bridge_api.preview(Preview::Failed { generation, base, root, message });
                                    } else {
                                        bridge_api.preview(Preview::Clear { generation });
                                        let mut current = active.lock().expect("preview lock");
                                        if current.get(&root) == Some(&generation) { current.remove(&root); }
                                    }
                                }
                                _ => {}
                            }
                        }, move || {
                            let roots: Vec<_> = std::mem::take(&mut *disconnect_progress_roots.lock().expect("bridge progress lock")).into_iter().collect();
                            disconnect_api.clear_bridged_progress(&roots);
                            for (_, generation) in std::mem::take(&mut *disconnect_active.lock().expect("preview lock")) {
                                disconnect_api.preview(zdirstat::daemon::Preview::Clear { generation });
                            }
                        }) => {}
                    }
                    direct.abort();
                    let _ = direct.await;
                });
            });
            (stop, thread)
        });
        let commit_api = api.clone();
        let progress_api = api.clone();
        let preview_api = api.clone();
        let (classification_stop, stopped) = tokio::sync::watch::channel(false);
        let mut classifications = Vec::new();
        let worker = if let Some(refresh) = refresh {
            let settings = WatchSettings {
                roots,
                // Direct MFT is classified separately; the durable writer is
                // always the native walk fallback.
                ntfs_mft: false,
                resumable_initial_walk: true,
                state_directory: Some(dunce::canonicalize(&data_dir)?),
                index_file: Some(database.clone()),
                observations_per_second: observation_rate.unwrap_or(WatchSettings::default().observations_per_second),
                ..WatchSettings::default()
            };
            let rate = settings.observations_per_second.get() as usize;
            let reconcile_interval = settings.reconcile_interval;
            let worker = WatchRuntime::start_revisions_with_preview(
                index.clone(),
                settings,
                refresh.clone(),
                move |revisions| Ok(commit_api.publish_revisions(revisions)?),
                move |progress| {
                    progress_api.progress(progress.into());
                },
                move |preview| preview_api.preview(preview),
            )?;
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            if classify {
                for candidate in candidates {
                    #[cfg(windows)] let (root, legacy, selected) = candidate;
                    #[cfg(not(windows))] let (root, legacy, ()) = candidate;
                    let token = api.begin_managed_classification(&root)?;
                    classifications.push(tokio::spawn(crate::daemon_cli::classify_managed_root(
                        root, token, #[cfg(windows)] selected, legacy, api.clone(), refresh.clone(), rate, true, false, true, reconcile_interval, stopped.clone(),
                    )));
                }
            }
            Some(worker)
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
                            crate::process_log::diagnostic(format_args!("zdirstat index follow: {error}"));
                            continue;
                        }
                    };
                    let end = cursor.0.saturating_add(64).min(watermark.0);
                    if end > cursor.0 {
                        let revisions: Vec<_> = ((cursor.0 + 1)..=end).map(Revision).collect();
                        if let Err(error) = api.publish_revisions(&revisions) {
                            crate::process_log::diagnostic(format_args!("zdirstat index follow: {error}"));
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
        classification_stop.send_replace(true);
        for mut task in classifications {
            if tokio::time::timeout(Duration::from_secs(5), &mut task).await.is_err() { task.abort(); }
        }
        if let Some(publisher) = publisher {
            publisher.abort();
        }
        if let Some((stop, thread)) = bridge_thread {
            let _ = stop.send(());
            let _ = thread.join();
        }
        drop(worker);
        drop(internal_paths);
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
        let (status, direct) = tokio::join!(
            tokio::time::timeout(Duration::from_millis(750), client.status()),
            tokio::time::timeout(
                Duration::from_millis(750),
                client.has_direct_mft_scope(&root)
            ),
        );
        let indexed = match status {
            Ok(Ok(status)) => status.roots.iter().any(|entry| {
                entry.configured != Some(false)
                    && (dunce::simplified(&root).starts_with(dunce::simplified(&entry.root))
                        || dunce::simplified(&canonical)
                            .starts_with(dunce::simplified(&entry.root)))
            }),
            _ => false,
        };
        indexed || matches!(direct, Ok(Ok(true)))
    })
}

/// Discovery is bounded and read-only. Older servers without the direct API
/// continue through the regular indexed path.
pub(super) fn direct_service_supports(client: &Client, root: &Path) -> bool {
    runtime().is_ok_and(|runtime| {
        runtime.block_on(async {
            matches!(
                tokio::time::timeout(
                    Duration::from_millis(750),
                    client.has_direct_mft_scope(root)
                )
                .await,
                Ok(Ok(true))
            )
        })
    })
}

pub(super) fn configured_walk_supports(client: &Client, root: &Path) -> Result<bool, FrameError> {
    Ok(runtime()?
        .block_on(client.configured_refresh_scope(root))?
        .is_some())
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
    let download = |completed, total| {
        tracker.update(
            zdirstat::loading::LoadingKind::RemoteIndexBytes,
            completed,
            total,
        );
    };
    if direct_service_supports(&client, &root)
        || (canonical != root && direct_service_supports(&client, &canonical) && {
            root = canonical.clone();
            true
        })
    {
        tracker.update(zdirstat::loading::LoadingKind::RemoteMftDirectory, 0, None);
        return runtime
            .block_on(api::direct_snapshot::load(&client, &root, tracker.as_ref()))
            .map(|snapshot| (snapshot, None))
            .map_err(|error| existing_direct_error(&client, error));
    }
    let cached = runtime
        .block_on(async {
            match client.snapshot_with_progress(&root, &download).await {
                Err(api::Error::Response { status, code, .. })
                    if canonical != root && (status == 404 || code == "invalid_request") =>
                {
                    root = canonical;
                    client.snapshot_with_progress(&root, &download).await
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
                crate::process_log::diagnostic(format_args!(
                    "zdirstat cannot start indexed catch-up: {error}"
                ));
                None
            }
        };
        return Ok((snapshot, catch_up));
    }

    tracker.update(zdirstat::loading::LoadingKind::RemoteIndex, 0, None);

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
                    .snapshot_with_progress(&root, &download)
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

pub(super) struct CatchUp {
    worker: thread::JoinHandle<Result<RefreshReply, String>>,
    root: PathBuf,
}

impl CatchUp {
    fn start(client: Client, root: PathBuf) -> io::Result<Self> {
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
            Ok(Ok(RefreshReply::Busy)) => crate::process_log::diagnostic(format_args!(
                "zdirstat indexed refresh is busy for {root:?}"
            )),
            Ok(Err(error)) => crate::process_log::diagnostic(format_args!(
                "zdirstat indexed refresh for {root:?}: {error}"
            )),
            Err(_) => crate::process_log::diagnostic(format_args!(
                "zdirstat indexed refresh worker failed for {root:?}"
            )),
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
    mut preview: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
    cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Snapshot, FrameError> {
    let (tracker, _animation) =
        loading_with_cancellation(args, zdirstat::loading::LoadingKind::RemoteIndex, cancelled);
    let client = client(config, args)?;
    let path = crate::local_input::expand_home(requested)?;
    let root = std::path::absolute(path)?;
    let canonical = dunce::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let direct_root = if direct_service_supports(&client, &root) {
        Some(root.clone())
    } else if canonical != root && direct_service_supports(&client, &canonical) {
        Some(canonical.clone())
    } else {
        None
    };
    if let Some(direct_root) = direct_root {
        tracker.update(zdirstat::loading::LoadingKind::RemoteMftDirectory, 0, None);
        if let Some(publish) = preview.as_deref_mut() {
            return runtime()?
                .block_on(api::source::cancel_remote(
                    tracker.as_ref(),
                    api::direct_snapshot::load_existing_with_preview(
                        &client,
                        &direct_root,
                        tracker.as_ref(),
                        publish,
                    ),
                ))?
                .map_err(|error| existing_direct_error(&client, error));
        }
        return runtime()?
            .block_on(api::source::cancel_remote(
                tracker.as_ref(),
                api::direct_snapshot::load_existing(&client, &direct_root, tracker.as_ref()),
            ))?
            .map_err(|error| existing_direct_error(&client, error));
    }
    if let Some(preview) = preview.as_deref_mut() {
        use zdirstat::loading::SnapshotSource;
        let mut source = api::source::RemoteIndexSource {
            client: client.clone(),
            requested: root.clone(),
            canonical: canonical.clone(),
        };
        let mut published = false;
        let result = source.load(tracker.as_ref(), &mut |snapshot| {
            published = true;
            preview(Some(snapshot))
        });
        match result {
            Ok(snapshot) => return Ok(snapshot),
            // A server may not support the paged protocol. Before displaying
            // any preview, retain the existing snapshot compatibility path.
            Err(error)
                if !published
                    && !error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::Interrupted) => {}
            Err(error) => return Err(error),
        }
    }
    let runtime = runtime()?;
    let download = |completed, total| {
        tracker.update(
            zdirstat::loading::LoadingKind::RemoteIndexBytes,
            completed,
            total,
        );
    };
    // An exact indexed root can be read directly, including from older
    // servers that do not expose a status or directory-discovery endpoint.
    // Subdirectories and oversized roots continue through scoped lookup.
    match runtime.block_on(api::source::cancel_remote(
        tracker.as_ref(),
        client.snapshot_with_progress(&root, &download),
    ))? {
        Ok(response) if response.snapshot.is_some() => {
            let snapshot = response.snapshot.unwrap().into_snapshot()?;
            if dunce::simplified(&snapshot.root().path) != dunce::simplified(&root)
                && dunce::simplified(&snapshot.root().path) != dunce::simplified(&canonical)
            {
                return Err("indexed API returned a different root".into());
            }
            tracker.update(
                zdirstat::loading::LoadingKind::RemoteIndex,
                0,
                Some(snapshot.root().descendants.files),
            );
            for entry in snapshot.entries() {
                if entry.kind == zdirstat::snapshot::EntryKind::File {
                    tracker.advance(1);
                }
            }
            tracker.finish();
            return Ok(snapshot);
        }
        Ok(_)
        | Err(api::Error::Response {
            status: 400 | 404 | 422,
            ..
        }) => {}
        Err(error) => return Err(error.into()),
    }
    let resolve = || {
        runtime.block_on(api::source::cancel_remote(
            tracker.as_ref(),
            client.existing_index_directory(&root, &canonical, true, true),
        ))
    };
    let mut initial = match resolve()? {
        Ok(initial) => initial,
        // Legacy servers without directory paging can still serve a root snapshot.
        Err(api::Error::Response { status: 404, .. }) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(preview) = preview {
        for attempt in 0..3 {
            let Some(selected) = &initial else { break };
            let mut source = api::source::RemoteIndexSource {
                client: client.clone(),
                requested: root.clone(),
                canonical: canonical.clone(),
            };
            let mut published = false;
            let result = source.load_scoped(selected, tracker.as_ref(), &mut |snapshot| {
                published = true;
                preview(Some(snapshot))
            });
            match result {
                Ok(snapshot) => return Ok(snapshot),
                Err(error)
                    if !published
                        && !error
                            .downcast_ref::<io::Error>()
                            .is_some_and(|e| e.kind() == io::ErrorKind::Interrupted) =>
                {
                    break;
                }
                Err(error)
                    if error
                        .downcast_ref::<api::Error>()
                        .is_some_and(api::Error::watermark_changed) =>
                {
                    tracker.update(zdirstat::loading::LoadingKind::RemoteIndex, 0, None);
                    if preview(None).is_break() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "remote index loading cancelled",
                        )
                        .into());
                    }
                    initial = resolve()??;
                    if attempt == 2 {
                        // Keep the existing bounded snapshot fallback for a
                        // busy service after discarding every stale preview.
                        break;
                    }
                }
                Err(error)
                    if matches!(
                        error.downcast_ref::<api::Error>(),
                        Some(api::Error::Response { status: 404, .. })
                    ) =>
                {
                    tracker.update(zdirstat::loading::LoadingKind::RemoteIndex, 0, None);
                    if preview(None).is_break() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "remote index loading cancelled",
                        )
                        .into());
                    }
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    for attempt in 0..3 {
        let Some(selected) = &initial else { break };
        tracker.update(
            zdirstat::loading::LoadingKind::RemoteIndex,
            0,
            Some(selected.directory.descendants.files),
        );
        let response = runtime.block_on(api::source::cancel_remote(
            tracker.as_ref(),
            client.scoped_snapshot_at_with_progress(
                &selected.source.path,
                &selected.directory.path,
                Some(selected.revision),
                &download,
            ),
        ))?;
        match response {
            Ok(response) if response.watermark != selected.revision => {}
            Ok(response) => return finish_scoped_snapshot(response, selected, &tracker),
            Err(error) if error.watermark_changed() => {}
            Err(api::Error::Response { status: 404, .. }) => break, // Older servers lack scoped snapshots.
            Err(error) => return Err(format!("indexed API {}: {error}", client.endpoint()).into()),
        }
        if attempt == 2 {
            // Keep existing reads available on a busy service. The count
            // from the older revision is no longer reliable.
            tracker.update(zdirstat::loading::LoadingKind::RemoteIndex, 0, None);
            match runtime.block_on(api::source::cancel_remote(
                tracker.as_ref(),
                client.scoped_snapshot_at_with_progress(
                    &selected.source.path,
                    &selected.directory.path,
                    None,
                    &download,
                ),
            ))? {
                Ok(response) => return finish_scoped_snapshot(response, selected, &tracker),
                Err(api::Error::Response { status: 404, .. }) => break,
                Err(error) => {
                    return Err(format!("indexed API {}: {error}", client.endpoint()).into());
                }
            }
        }
        initial = resolve()??;
    }
    tracker.update(zdirstat::loading::LoadingKind::RemoteIndex, 0, None);
    let (source_root, source_canonical) = initial.as_ref().map_or_else(
        || (root.clone(), canonical.clone()),
        |initial| (initial.source.path.clone(), initial.source.path.clone()),
    );
    let mut source = api::source::RemoteIndexSource {
        client: client.clone(),
        requested: source_root,
        canonical: source_canonical,
    };
    let snapshot = source
        .load_without_preview(tracker.as_ref())
        .map_err(|error| format!("indexed API {}: {error}. Start the service or foreground server and check the endpoint and TLS settings", client.endpoint()))?;
    if let Some(initial) = initial {
        let entry = snapshot
            .entries()
            .find(|entry| entry.id == initial.directory.id && entry.path == initial.directory.path)
            .ok_or("requested indexed directory changed while loading; retry")?;
        snapshot
            .subtree(entry.id)
            .ok_or_else(|| "requested indexed directory is unavailable".into())
    } else {
        Ok(snapshot)
    }
}

fn finish_scoped_snapshot(
    response: api::SnapshotResponse,
    selected: &api::LocalDirectory,
    tracker: &zdirstat::loading::LoadingTracker,
) -> Result<Snapshot, FrameError> {
    let snapshot = response
        .snapshot
        .ok_or("requested indexed directory is unavailable")?
        .into_snapshot()?;
    if snapshot.root().id != selected.directory.id
        || snapshot.root().path != selected.directory.path
    {
        return Err("requested indexed directory changed while loading; retry".into());
    }
    tracker.update(
        zdirstat::loading::LoadingKind::RemoteIndex,
        snapshot
            .entries()
            .filter(|entry| entry.kind == zdirstat::snapshot::EntryKind::File)
            .count() as u64,
        None,
    );
    tracker.finish();
    Ok(snapshot)
}

pub(super) fn local_database(args: &ArgMatches) -> Result<PathBuf, FrameError> {
    if let Some(path) = args.get_one::<PathBuf>("index-file") {
        return Ok(crate::local_input::expand_home(path)?);
    }
    Ok(crate::index_cli::default_data_dir()?.join("index.sqlite3"))
}

/// A named index is authoritative. Otherwise prefer an existing indexed
/// scope, and use a local MFT reader only when MFT mode was selected and the
/// default database has no matching scope. Database errors remain errors.
pub(super) fn use_local_mft(args: &ArgMatches, requested: &Path) -> Result<bool, FrameError> {
    if args.get_one::<PathBuf>("index-file").is_some()
        || !args
            .get_one::<String>("scan-method")
            .is_some_and(|method| method == "mft")
    {
        return Ok(false);
    }
    let database = local_database(args)?;
    match fs::symlink_metadata(&database) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => {
            return Err(format!("cannot inspect local index {database:?}: {error}").into());
        }
        Ok(_) => {}
    }
    let read = Index::read_existing(&database)
        .map_err(|error| format!("cannot read local index {database:?}: {error}"))?;
    let root = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let canonical = dunce::canonicalize(&root).unwrap_or_else(|_| root.clone());
    for source in read.roots()? {
        for candidate in [&root, &canonical] {
            if let Some(mapped) = zdirstat::query::scope_in_root(candidate, &source)
                && read.by_path(&source, &mapped)?.is_some()
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn require_refreshed_entries(snapshot: Snapshot) -> Result<Snapshot, FrameError> {
    if snapshot.entries().any(|entry| entry.stale) {
        return Err("refresh retained stale entries; a refreshed-only view is unavailable".into());
    }
    Ok(snapshot)
}

/// Scan and commit under the same writer lease used by the local service.
pub(super) fn open_local_refreshed(
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    refresh_local_index(args, requested, true, None, None)?
        .ok_or_else(|| "refresh produced no committed snapshot".into())
}

pub(super) fn open_local_refreshed_with_preview(
    args: &ArgMatches,
    requested: &Path,
    preview: &mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>,
    cancellation: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Snapshot, FrameError> {
    refresh_local_index(args, requested, true, Some(preview), Some(cancellation))?
        .ok_or_else(|| "refresh produced no committed snapshot".into())
}

/// Refresh for a paged search without materializing the whole snapshot.
pub(super) fn refresh_local_search(args: &ArgMatches, requested: &Path) -> Result<(), FrameError> {
    refresh_local_index(args, requested, false, None, None).map(|_| ())
}

fn refresh_local_index(
    args: &ArgMatches,
    requested: &Path,
    snapshot: bool,
    mut preview: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
    cancellation: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Option<Snapshot>, FrameError> {
    let root = crate::local_input::resolve_directory(requested)?;
    let database = local_database(args)?;
    let parent = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (_lease, database) = WriterLease::acquire_for_index(parent, &database)?;
    let index = Index::open(&database)?;
    let _requested_internal =
        zdirstat::daemon::ServiceInternalPaths::register_index_files(&database, parent)?;
    let _internal = zdirstat::daemon::ServiceInternalPaths::register_index_files(
        &database,
        database.parent().ok_or("index has no parent directory")?,
    )?;
    let unicode = args
        .get_one::<String>("glyphs")
        .is_none_or(|glyphs| glyphs != "ascii");
    let mut progress = crate::local_input::ScanProgress::new(true, unicode);
    let ntfs_mft = args
        .get_one::<String>("scan-method")
        .is_some_and(|value| value == "mft");
    let cancellation =
        cancellation.unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let mut preview_index = if preview.is_some() {
        Some(zdirstat::index::preview::ScanPreview::new(root.clone())?)
    } else {
        None
    };
    let mut preview_error = None;
    let mut next_preview = std::time::Instant::now();
    let update = index.scan_with_method_cancellable(&root, ntfs_mft, || cancellation.load(std::sync::atomic::Ordering::Acquire), |event| {
        if cancellation.load(std::sync::atomic::Ordering::Acquire) {
            return std::ops::ControlFlow::Break(());
        }
        progress.observe(&event);
        let root_observed = matches!(&event, zdirstat::scan::ScanEvent::Observed(observation) if observation.path == root);
        if let (Some(index), Some(publish)) = (preview_index.as_mut(), preview.as_deref_mut()) {
            match index.accept(event) {
                Ok(true) => {
                    if publish(None).is_break() { return std::ops::ControlFlow::Break(()); }
                }
                Ok(false) => {}
                Err(error) => {
                    preview_error = Some(error);
                    return std::ops::ControlFlow::Break(());
                }
            }
            let now = std::time::Instant::now();
            if root_observed || now >= next_preview {
                match index.snapshot() {
                    Ok(Some(snapshot)) => {
                        if publish(Some(snapshot)).is_break() { return std::ops::ControlFlow::Break(()); }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        preview_error = Some(error);
                        return std::ops::ControlFlow::Break(());
                    }
                }
                next_preview = now + std::time::Duration::from_millis(500);
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    if let Some(error) = preview_error {
        return Err(error.into());
    }
    if cancellation.load(std::sync::atomic::Ordering::Acquire) {
        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
    }
    let update = update?;
    progress.saving_index();
    index.commit_revision_cancellable(&[update], Arc::clone(&cancellation))?;
    let read = index.read()?;
    let mut after = None;
    let mut loaded = 0_u64;
    progress.loading_index(0, None);
    loop {
        if cancellation.load(std::sync::atomic::Ordering::Acquire) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
        }
        let page = read.entries_after(&root, after, 512)?;
        if page.is_empty() {
            break;
        }
        loaded = loaded.saturating_add(page.len() as u64);
        progress.loading_index(loaded, None);
        if page.iter().any(|entry| entry.entry.stale) {
            return Err(
                "refresh retained stale entries; a refreshed-only view is unavailable".into(),
            );
        }
        after = page.last().map(|entry| entry.entry.id);
    }
    if loaded == 0 {
        return Err("refresh produced no committed snapshot".into());
    }
    if snapshot {
        progress.loading_index(0, Some(loaded));
        let mut pending_progress = 0_u64;
        let snapshot = read
            .snapshot_cancellable_with_progress(&root, &cancellation, || {
                pending_progress += 1;
                if pending_progress == 256 {
                    progress.advance_loading(pending_progress);
                    pending_progress = 0;
                }
            })?
            .ok_or("refresh produced no committed snapshot")?;
        if pending_progress != 0 {
            progress.advance_loading(pending_progress);
        }
        return require_refreshed_entries(snapshot).map(Some);
    }
    Ok(None)
}

pub(super) fn open_server_refreshed(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
    preview: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
    cancellation: Option<Arc<std::sync::atomic::AtomicBool>>,
    skip_direct: bool,
) -> Result<Snapshot, FrameError> {
    refresh_server_index(
        config,
        args,
        requested,
        preview,
        cancellation,
        skip_direct,
        false,
    )?
    .0
    .ok_or_else(|| "refreshed index requires a paged view".into())
}

/// Refresh a walk-backed search without requiring a materialized snapshot.
pub(super) fn refresh_server_search(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<PathBuf, FrameError> {
    refresh_server_index(config, args, requested, None, None, true, true).map(|(_, root)| root)
}

fn refresh_server_index(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
    mut preview: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
    cancellation: Option<Arc<std::sync::atomic::AtomicBool>>,
    skip_direct: bool,
    allow_paged: bool,
) -> Result<(Option<Snapshot>, PathBuf), FrameError> {
    let root = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let canonical = fs::canonicalize(&root).unwrap_or(root);
    let client = client(config, args)?;
    let (tracker, _animation) = loading_with_cancellation(
        args,
        zdirstat::loading::LoadingKind::RemoteIndex,
        cancellation,
    );
    if !skip_direct && direct_service_supports(&client, &canonical) {
        let direct = if let Some(publish) = preview.as_deref_mut() {
            runtime()?.block_on(api::source::cancel_remote(
                tracker.as_ref(),
                api::load_fresh_direct_with_preview(&client, &canonical, tracker.as_ref(), publish),
            ))?
        } else {
            runtime()?.block_on(api::source::cancel_remote(
                tracker.as_ref(),
                api::load_fresh_direct(&client, &canonical, tracker.as_ref()),
            ))?
        };
        match direct {
            Ok(snapshot) => {
                return require_refreshed_entries(snapshot)
                    .map(|snapshot| (Some(snapshot), canonical));
            }
            Err(api::Error::DirectSnapshotLimit) => {
                return Err(Box::new(api::Error::DirectSnapshotLimit));
            }
            Err(
                error @ (api::Error::DirectUnavailable
                | api::Error::DirectRestartFailed(_)
                | api::Error::DirectResnapshot),
            ) => {
                // A failed direct candidate may have been replaced by a walk
                // worker. Only a configured walk root authorizes a retry.
                if runtime()?
                    .block_on(api::source::cancel_remote(
                        tracker.as_ref(),
                        client.configured_refresh_scope(&canonical),
                    ))??
                    .is_none()
                {
                    return Err(format!("direct MFT refresh {}: {error}", client.endpoint()).into());
                }
                tracker.reset();
            }
            Err(error) => {
                return Err(format!("direct MFT refresh {}: {error}", client.endpoint()).into());
            }
        }
    }
    let (refresh_root, scope) = runtime()?
        .block_on(api::source::cancel_remote(
            tracker.as_ref(),
            client.configured_refresh_scope(&canonical),
        ))??
        .ok_or("requested directory is outside the service's configured refresh roots")?;
    let cancelled = tokio::sync::Notify::new();
    let directory = Arc::new(std::sync::Mutex::new(api::PreviewBrowse::default()));
    let mut preview_epoch = None;
    let snapshot = runtime()?
        .block_on(api::source::cancel_remote(tracker.as_ref(), async { tokio::select! {
        result = api::stream_forced_refresh_browsing(
            &client,
            &refresh_root,
            directory,
            &scope,
            |update| match update {
                api::ForcedRefreshUpdate::Committed { .. } => {}
                api::ForcedRefreshUpdate::Progress(progress) => {
                    tracker.update(progress.kind, progress.completed, progress.total)
                }
                api::ForcedRefreshUpdate::Preview(snapshot) => {
                    preview_epoch = None;
                    let files = snapshot
                        .entries()
                        .filter(|entry| entry.kind == zdirstat::snapshot::EntryKind::File)
                        .count();
                    tracker.update(
                        zdirstat::loading::LoadingKind::RemoteIndex,
                        files as u64,
                        None,
                    );
                    if let Some(publish) = preview.as_deref_mut() {
                        let scoped = snapshot.entries().find(|entry| entry.path == scope)
                            .and_then(|entry| snapshot.subtree(entry.id));
                        if publish(scoped).is_break() { cancelled.notify_one(); }
                    }
                }
                api::ForcedRefreshUpdate::Clear => {
                    preview_epoch = None;
                    tracker.reset();
                    if let Some(publish) = preview.as_deref_mut() && publish(None).is_break() { cancelled.notify_one(); }
                }
                api::ForcedRefreshUpdate::Paged {
                    descriptor: paged, page, ..
                } => {
                    tracker.update(zdirstat::loading::LoadingKind::Files, paged.files_sized,
                        Some(paged.files_found.max(paged.files_sized)));
                    if let Some(publish) = preview.as_deref_mut() {
                        if preview_epoch != Some(paged.epoch) {
                            preview_epoch = Some(paged.epoch);
                            if publish(None).is_break() { cancelled.notify_one(); }
                        }
                        if let Some(page) = page {
                            match zdirstat::tui::provisional_page_snapshot(page) {
                                Ok(snapshot) => {
                                    let scoped = snapshot.entries().find(|entry| entry.path == scope)
                                        .and_then(|entry| snapshot.subtree(entry.id));
                                    if publish(scoped).is_break() { cancelled.notify_one(); }
                                }
                                Err(_) => { let _ = publish(None); cancelled.notify_one(); }
                            }
                        }
                    }
                },
                api::ForcedRefreshUpdate::Verifying { checked } => {
                    tracker.update(zdirstat::loading::LoadingKind::RemoteIndex, checked, None)
                }
                api::ForcedRefreshUpdate::Problem(_) => {}
            },
        ) => result,
        _ = cancelled.notified() => Err("refresh preview cancelled".into()),
        }}))?
        .map_err(|error| format!("indexed API {}: {error}", client.endpoint()))?;
    let snapshot = match snapshot {
        api::ForcedRefreshResult::Snapshot { snapshot, .. } => snapshot,
        api::ForcedRefreshResult::Paged { root, .. } if allow_paged => return Ok((None, root)),
        api::ForcedRefreshResult::Paged { .. } => {
            return Err("refreshed index requires a paged view".into());
        }
    };
    let snapshot = if scope == refresh_root {
        snapshot
    } else {
        let entry = snapshot
            .entries()
            .find(|entry| entry.path == scope)
            .ok_or("requested directory was not observed during the refresh")?;
        snapshot
            .subtree(entry.id)
            .ok_or("requested directory is not a refreshable subtree")?
    };
    require_refreshed_entries(snapshot).map(|snapshot| (Some(snapshot), refresh_root))
}

#[cfg(test)]
fn open_local_existing(args: &ArgMatches, requested: &Path) -> Result<Snapshot, FrameError> {
    open_local_existing_with_preview(args, requested, None, None)
}

pub(super) fn open_local_existing_with_preview(
    args: &ArgMatches,
    requested: &Path,
    preview: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
    cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Snapshot, FrameError> {
    use zdirstat::loading::{LoadingKind, SnapshotSource};
    let database = local_database(args)?;
    let root = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    let use_mft = use_local_mft(args, &root)?;
    let (tracker, _animation) = loading_with_cancellation(
        args,
        if use_mft {
            LoadingKind::LocalMftRoot
        } else {
            LoadingKind::LocalIndex
        },
        cancelled,
    );
    let mut source: Box<dyn SnapshotSource> = if use_mft {
        Box::new(api::LocalDirectMftSource { root })
    } else {
        Box::new(zdirstat::index::source::LocalIndexSource {
            database,
            requested: root,
        })
    };
    match preview {
        Some(publish) => source.load_with_invalidation(tracker.as_ref(), publish),
        None => source.load(tracker.as_ref(), &mut |_| {
            std::ops::ControlFlow::Continue(())
        }),
    }
}

pub(super) fn loading(
    args: &ArgMatches,
    kind: zdirstat::loading::LoadingKind,
) -> (
    Arc<zdirstat::loading::LoadingTracker>,
    zdirstat::loading::TerminalLoading,
) {
    loading_with_cancellation(args, kind, None)
}

pub(super) fn loading_with_cancellation(
    args: &ArgMatches,
    kind: zdirstat::loading::LoadingKind,
    cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> (
    Arc<zdirstat::loading::LoadingTracker>,
    zdirstat::loading::TerminalLoading,
) {
    let tracker = Arc::new(match cancelled {
        Some(cancelled) => zdirstat::loading::LoadingTracker::with_cancellation(kind, cancelled),
        None => zdirstat::loading::LoadingTracker::new(kind),
    });
    let unicode = args
        .get_one::<String>("glyphs")
        .is_none_or(|glyphs| glyphs != "ascii");
    let animation = zdirstat::loading::TerminalLoading::start(tracker.clone(), true, unicode);
    (tracker, animation)
}

fn existing_direct_error(client: &Client, error: api::Error) -> FrameError {
    if matches!(error, api::Error::DirectSnapshotLimit) {
        Box::new(error)
    } else {
        connect_error(client, error).into()
    }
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

fn first_scan_loading(progress: &api::Progress) -> zdirstat::loading::LoadingProgress {
    use zdirstat::loading::{LoadingKind, LoadingProgress};
    if progress.phase == RefreshPhase::Committing {
        LoadingProgress {
            kind: LoadingKind::SavingIndex,
            completed: progress.observed,
            total: None,
        }
    } else {
        progress.display_loading().unwrap_or(LoadingProgress {
            kind: LoadingKind::RemoteIndex,
            completed: progress.observed,
            total: None,
        })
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
                        if let Some(progress) = roots.into_iter().find(|progress| {
                            dunce::simplified(&progress.root) == dunce::simplified(root)
                        }) {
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
                                    let loading = first_scan_loading(&progress);
                                    tracker.update(loading.kind, loading.completed, loading.total);
                                }
                                last_progress = Some(progress);
                            }
                        }
                    }
                    Ok(StreamEvent::Commit { commit })
                        if commit.roots.iter().any(|delta| {
                            dunce::simplified(&delta.root) == dunce::simplified(root)
                        }) =>
                    {
                        break;
                    }
                    Ok(StreamEvent::CommitPaged { .. } | StreamEvent::Resnapshot { .. }) => break,
                    Ok(_) => {}
                    Err(error) if retryable(&error) => break,
                    Err(error) => return Err(connect_error(client, error)),
                }
            },
            Err(error) if retryable(&error) => {}
            Err(error) => return Err(connect_error(client, error)),
        }
        let (activity, activity_rx) = tokio::sync::watch::channel(0_u64);
        // A probe can take longer than the original deadline while bytes keep
        // arriving. Preserve that activity when returning to the stream loop;
        // otherwise a successful, still-empty probe immediately times out.
        let active_past_deadline = std::sync::atomic::AtomicBool::new(false);
        let fetch = async {
            let report = |completed, total| {
                activity.send_replace(completed);
                if completed > 0 && Instant::now() >= deadline {
                    active_past_deadline.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(tracker) = tracker {
                    tracker.update(
                        zdirstat::loading::LoadingKind::RemoteIndexBytes,
                        completed,
                        total,
                    );
                }
            };
            client.snapshot_with_progress(root, &report).await
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        match zdirstat::loading::timeout_on_inactivity(remaining, idle_timeout, activity_rx, fetch)
            .await
            .map_err(|_| expired())?
        {
            Ok(latest) => {
                if let Some(snapshot) = latest.snapshot {
                    return snapshot.into_snapshot().map_err(|error| error.to_string());
                }
                if active_past_deadline.load(std::sync::atomic::Ordering::Relaxed) {
                    deadline = Instant::now() + idle_timeout;
                }
                after = latest.watermark;
                if let Some(tracker) = tracker {
                    let loading = last_progress.as_ref().map(first_scan_loading).unwrap_or(
                        zdirstat::loading::LoadingProgress {
                            kind: zdirstat::loading::LoadingKind::RemoteIndex,
                            completed: 0,
                            total: None,
                        },
                    );
                    tracker.update(loading.kind, loading.completed, loading.total);
                }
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

    #[cfg(windows)]
    #[tokio::test]
    async fn first_snapshot_recognizes_commit_with_equivalent_windows_root_spelling() {
        use zdirstat::index::{Commit, RootDelta};

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let event_root = dunce::simplified(&root).to_owned();
        assert_ne!(root, event_root);
        let connections = Arc::new(AtomicUsize::new(0));
        let routes = Router::new()
            .route(
                "/v1/snapshot",
                post(|| async {
                    Json(SnapshotResponse {
                        watermark: Revision(1),
                        snapshot: None,
                    })
                }),
            )
            .route(
                "/v1/stream",
                get(move |ws: WebSocketUpgrade| {
                    let root = event_root.clone();
                    let connections = connections.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let event = if connections.fetch_add(1, Ordering::Relaxed) == 0 {
                                StreamEvent::Commit {
                                    commit: Commit {
                                        revision: Revision(1),
                                        roots: vec![RootDelta {
                                            root,
                                            entries: Vec::new(),
                                            reference_at: std::time::SystemTime::UNIX_EPOCH,
                                            completed_scan: None,
                                            subtree_scans: Vec::new(),
                                        }],
                                    },
                                }
                            } else {
                                StreamEvent::Progress {
                                    roots: vec![Progress {
                                        root,
                                        phase: RefreshPhase::Failed,
                                        observed: 0,
                                        issues: 1,
                                        message: Some("deliberate failure".into()),
                                        loading: None,
                                    }],
                                }
                            };
                            let _ = socket
                                .send(Message::Text(serde_json::to_string(&event).unwrap().into()))
                                .await;
                            // The client must act on the commit without waiting for
                            // this connection to close.
                            tokio::time::sleep(Duration::from_secs(2)).await;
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
        let error = first_snapshot(&client, &root, Revision(0), Duration::from_secs(1), None)
            .await
            .unwrap_err();
        assert!(error.contains("deliberate failure"), "{error}");
        server.abort();
    }

    #[test]
    fn direct_preview_limit_keeps_its_type_for_handoff() {
        let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
        let limit = existing_direct_error(&client, api::Error::DirectSnapshotLimit);
        assert!(matches!(
            limit.downcast_ref::<api::Error>(),
            Some(api::Error::DirectSnapshotLimit)
        ));
        let other = existing_direct_error(&client, api::Error::DirectUnavailable);
        assert!(other.downcast_ref::<api::Error>().is_none());
    }

    #[tokio::test]
    async fn commit_work_extends_deadline_only_when_it_advances() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let event_root = root.clone();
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
                get(move |ws: WebSocketUpgrade| {
                    let root = event_root.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            for n in 1..=4 {
                                let event = StreamEvent::Progress {
                                    roots: vec![Progress {
                                        root: root.clone(),
                                        phase: RefreshPhase::Committing,
                                        observed: 42,
                                        issues: 0,
                                        message: Some(format!("Database work: {n}")),
                                        loading: None,
                                    }],
                                };
                                if socket
                                    .send(Message::Text(
                                        serde_json::to_string(&event).unwrap().into(),
                                    ))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                tokio::time::sleep(Duration::from_millis(120)).await;
                            }
                            // Keep the connection open with no further work: it must eventually time out.
                            tokio::time::sleep(Duration::from_secs(1)).await;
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
        let started = tokio::time::Instant::now();
        let result = first_snapshot(
            &client,
            &root,
            Revision(0),
            Duration::from_millis(300),
            None,
        )
        .await;
        assert!(result.unwrap_err().contains("timed out waiting"));
        assert!(started.elapsed() >= Duration::from_millis(600));
        server.abort();
    }

    #[tokio::test]
    async fn reconnect_restores_commit_loading_after_snapshot_probe() {
        use zdirstat::loading::{LoadingKind, LoadingProgress, LoadingSource, LoadingTracker};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let progress = serde_json::to_string(&StreamEvent::Progress {
            roots: vec![Progress {
                root: root.clone(),
                phase: RefreshPhase::Committing,
                observed: 42,
                issues: 0,
                message: None,
                loading: Some(LoadingProgress {
                    kind: LoadingKind::Files,
                    completed: 10,
                    total: Some(42),
                }),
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
                get(move |ws: WebSocketUpgrade| {
                    let progress = progress.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let _ = socket.send(Message::Text(progress.into())).await;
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
        let tracker = LoadingTracker::new(LoadingKind::RemoteIndex);
        let result = first_snapshot(
            &client,
            &root,
            Revision(0),
            Duration::from_millis(500),
            Some(&tracker),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            tracker.progress(),
            LoadingProgress {
                kind: LoadingKind::SavingIndex,
                completed: 42,
                total: None
            }
        );
        server.abort();
    }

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
                loading: None,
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

    #[tokio::test]
    async fn active_empty_snapshot_download_preserves_time_for_next_stream() {
        for show_progress in [true, false] {
            check_active_empty_snapshot_download(show_progress).await;
        }
    }

    async fn check_active_empty_snapshot_download(show_progress: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let event_root = root.clone();
        let routes = Router::new()
            .route(
                "/v1/snapshot",
                post(|| async {
                    let body = serde_json::to_vec(&SnapshotResponse {
                        watermark: Revision(0),
                        snapshot: None,
                    })
                    .unwrap();
                    let stream =
                        futures_util::stream::unfold((body, 0), |(body, part)| async move {
                            if part == 6 {
                                return None;
                            }
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            let start = body.len() * part / 6;
                            let end = body.len() * (part + 1) / 6;
                            Some((
                                Ok::<_, std::io::Error>(body[start..end].to_vec()),
                                (body, part + 1),
                            ))
                        });
                    axum::body::Body::from_stream(stream)
                }),
            )
            .route(
                "/v1/stream",
                get(move |ws: WebSocketUpgrade| {
                    let connections = connections.clone();
                    let root = event_root.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            if connections.fetch_add(1, Ordering::Relaxed) > 0 {
                                let event = StreamEvent::Progress {
                                    roots: vec![Progress {
                                        root,
                                        phase: RefreshPhase::Failed,
                                        observed: 0,
                                        issues: 1,
                                        message: Some("deliberate failure".into()),
                                        loading: None,
                                    }],
                                };
                                let _ = socket
                                    .send(Message::Text(
                                        serde_json::to_string(&event).unwrap().into(),
                                    ))
                                    .await;
                            }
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
        let tracker =
            zdirstat::loading::LoadingTracker::new(zdirstat::loading::LoadingKind::RemoteIndex);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            first_snapshot(
                &client,
                &root,
                Revision(0),
                Duration::from_millis(900),
                show_progress.then_some(&tracker),
            ),
        )
        .await
        .expect("the retry completes")
        .unwrap_err();
        assert!(error.contains("deliberate failure"), "{error}");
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
                std::ffi::OsStr::new("--scan-method"),
                std::ffi::OsStr::new("walk"),
            ])
            .unwrap();
        let existing = open_local_existing(&args, &root).unwrap();
        let mut frames = 0;
        let previewed = open_local_existing_with_preview(
            &args,
            &root,
            Some(&mut |snapshot| {
                if let Some(snapshot) = snapshot {
                    assert_eq!(snapshot.root().path, root);
                    frames += 1;
                }
                std::ops::ControlFlow::Continue(())
            }),
            None,
        )
        .unwrap();
        assert!(frames > 0);
        assert_eq!(previewed.entries().count(), existing.entries().count());
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut cleared = false;
        let error = open_local_existing_with_preview(
            &args,
            &root,
            Some(&mut |snapshot| {
                cleared |= snapshot.is_none();
                std::ops::ControlFlow::Continue(())
            }),
            Some(cancelled),
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert!(cleared);
        let original = existing
            .entries()
            .find(|entry| entry.path == root.join("file"))
            .unwrap();
        assert_eq!(
            original.subtree_bytes.apparent,
            zdirstat::snapshot::Bytes::Known(3)
        );
        let mut refresh_frames = 0;
        let refreshed = open_local_refreshed_with_preview(
            &args,
            &root,
            &mut |snapshot| {
                if let Some(snapshot) = snapshot {
                    refresh_frames += 1;
                    if let Some(file) = snapshot
                        .entries()
                        .find(|entry| entry.path == root.join("file"))
                    {
                        assert_eq!(
                            file.observed_bytes.apparent,
                            zdirstat::snapshot::Bytes::Known(11)
                        );
                    }
                }
                std::ops::ControlFlow::Continue(())
            },
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        assert!(refresh_frames > 0);
        let latest = refreshed
            .entries()
            .find(|entry| entry.path == root.join("file"))
            .unwrap();
        assert_eq!(
            latest.subtree_bytes.apparent,
            zdirstat::snapshot::Bytes::Known(11)
        );
        fs::write(root.join("file"), b"changed again").unwrap();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(true));
        assert!(
            open_local_refreshed_with_preview(
                &args,
                &root,
                &mut |_| std::ops::ControlFlow::Continue(()),
                stopped,
            )
            .is_err()
        );
        let retained = open_local_existing(&args, &root).unwrap();
        assert_eq!(
            retained
                .entries()
                .find(|entry| entry.path == root.join("file"))
                .unwrap()
                .observed_bytes
                .apparent,
            zdirstat::snapshot::Bytes::Known(11)
        );
        let mut saw_frame = false;
        let interrupted = open_local_refreshed_with_preview(
            &args,
            &root,
            &mut |snapshot| {
                if snapshot.is_some() {
                    saw_frame = true;
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            },
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert!(saw_frame);
        assert!(interrupted.is_err());
        let retained = open_local_existing(&args, &root).unwrap();
        assert_eq!(
            retained
                .entries()
                .find(|entry| entry.path == root.join("file"))
                .unwrap()
                .observed_bytes
                .apparent,
            zdirstat::snapshot::Bytes::Known(11)
        );
    }

    #[test]
    fn local_refresh_excludes_its_index_and_lock_inside_the_scan_root() {
        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let database = root.join("chosen.sqlite3");
        fs::write(root.join("user-file"), b"data").unwrap();
        let args = crate::command()
            .try_get_matches_from([
                std::ffi::OsStr::new("zdirstat"),
                std::ffi::OsStr::new("--indexed"),
                std::ffi::OsStr::new("--index-file"),
                database.as_os_str(),
                std::ffi::OsStr::new("--scan-method"),
                std::ffi::OsStr::new("walk"),
            ])
            .unwrap();
        let snapshot = open_local_refreshed_with_preview(
            &args,
            &root,
            &mut |_| std::ops::ControlFlow::Continue(()),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("user-file"))
        );
        for name in [
            "chosen.sqlite3",
            "chosen.sqlite3-wal",
            "chosen.sqlite3-shm",
            "chosen.sqlite3-journal",
            "writer.lock",
        ] {
            assert!(
                !snapshot
                    .entries()
                    .any(|entry| entry.path == root.join(name)),
                "{name} was indexed"
            );
        }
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
