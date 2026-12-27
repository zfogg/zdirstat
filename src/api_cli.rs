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

pub(crate) fn indexed_args() -> [Arg; 6] {
    indexed_args_inner(true)
}

pub(crate) fn subcommand_indexed_args() -> [Arg; 6] {
    indexed_args_inner(false)
}

pub(crate) fn index_file_arg() -> Arg {
    Arg::new("index-file")
        .long("index-file")
        .value_name("DB")
        .value_parser(PathBufValueParser::new())
        .help("Read an existing local index database")
}

pub(crate) fn refresh_index_arg(conflicts_with_root_views: bool) -> Arg {
    let arg = Arg::new("refresh-index")
        .long("refresh-index")
        .action(ArgAction::SetTrue)
        .requires("indexed")
        .help("Force a full refresh before using indexed data");
    if conflicts_with_root_views {
        arg.conflicts_with_all(["view", "volumes"])
    } else {
        arg
    }
}

fn indexed_args_inner(conflicts_with_volumes: bool) -> [Arg; 6] {
    let mut indexed = Arg::new("indexed")
        .long("indexed")
        .value_name("true|false")
        .value_parser(clap_builder::value_parser!(bool))
        .num_args(0..=1)
        .require_equals(true)
        .default_missing_value("true")
        .help("Use the service index and request catch-up; false forces an in-process scan");
    let mut server = Arg::new("server")
        .long("server")
        .value_name("HOST_OR_URL")
        .conflicts_with_all(["endpoint", "index-file"])
        .help("Use the index server at this host or HTTP(S) origin");
    if conflicts_with_volumes {
        indexed = indexed.conflicts_with("volumes");
        server = server.conflicts_with("volumes");
    }
    [
        indexed,
        server,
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
                    .is_none_or(|v| v != "walk")
            {
                crate::local_input::expand_home(root).ok().and_then(|root| {
                    api::direct::supervisor::SelectedDirectRoot::capture(&root).ok()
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
            .is_none_or(|v| v != "walk")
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

pub(crate) fn runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

/// Probe the configured service without delaying local scans indefinitely.
pub(crate) fn service_is_live(config: &Config, args: &ArgMatches, requested: &Path) -> bool {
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
pub(crate) fn direct_service_supports(client: &Client, root: &Path) -> bool {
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

pub(crate) fn configured_walk_supports(client: &Client, root: &Path) -> Result<bool, FrameError> {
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

pub(super) enum CachedViewResult {
    /// O(1) fresh directory layout ready to paint directly without materializing N entries.
    Paged {
        projection: zdirstat::map::PagedTreeLayout,
        issues: Vec<zdirstat::snapshot::ScanIssue>,
        metrics: zdirstat::map::TerminalMetrics,
        clip: zdirstat::map::CellRect,
        catch_up: Option<CatchUp>,
    },
    /// O(1) fresh single-file snapshot (or live 1-stat refresh if modified in-flight).
    Snapshot {
        snapshot: Snapshot,
        catch_up: Option<CatchUp>,
    },
    /// Server DB is unindexed and not configured for this local path; caller should fall back to local scan.
    LocalFallback,
    /// Needs full delta/refresh via `api_cli::open`.
    NeedsOpen,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_cached_view(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
    treemap: zdirstat::map::Treemap,
    bounds: zdirstat::map::LayoutRect,
    metrics: zdirstat::map::TerminalMetrics,
    clip: zdirstat::map::CellRect,
    metric: zdirstat::snapshot::ByteMetric,
    age_source: zdirstat::map::AgeSource,
) -> Result<CachedViewResult, FrameError> {
    let client = client(config, args)?;
    let path = crate::local_input::expand_home(requested)?;
    let mut target = std::path::absolute(&path)?;
    let canonical = fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
    let runtime = runtime()?;

    let fetch_started = std::time::Instant::now();
    let make_req = |p: &Path| api::CachedViewRequest {
        path: p.to_path_buf(),
        metric,
        age_source,
        bounds,
        min_width: treemap.min_width(),
        min_height: treemap.min_height(),
    };
    let response = runtime.block_on(async {
        let first = client.cached_view(&make_req(&target)).await;
        match first {
            Ok(resp)
                if matches!(
                    resp.outcome,
                    api::CachedViewOutcome::Unindexed { configured: false }
                ) && canonical != target =>
            {
                target = canonical.clone();
                client.cached_view(&make_req(&target)).await
            }
            other => other,
        }
    });
    let server_fetch_ms = fetch_started.elapsed().as_secs_f64() * 1000.0;
    let response = match response {
        Ok(response) => response,
        Err(api::Error::Response { status: 404, .. }) => return Ok(CachedViewResult::NeedsOpen),
        Err(error) => return Err(connect_error(&client, error).into()),
    };

    match response.outcome {
        api::CachedViewOutcome::FreshFile {
            entry,
            reference_at,
            sync,
        } => {
            if client.is_loopback() {
                let reconcile_started = std::time::Instant::now();
                let live_result = zdirstat::scan::reconcile::observe_single_path(&entry.path);
                let reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0;
                match live_result {
                    Ok((live, issues)) if issues.is_empty() => {
                        let unchanged = live.kind == entry.kind
                            && live.object == entry.object
                            && live.modified_at == entry.modified_at
                            && live.bytes == entry.observed_bytes;
                        if unchanged {
                            let snapshot = zdirstat::scan::reconcile::single_entry_snapshot(
                                entry,
                                reference_at,
                            )?;
                            zdirstat::profile::update(|p| {
                                p.mode = "server_o1_file".into();
                                p.scan_method = "indexed".into();
                                p.db_hit = true;
                                p.o1_fast_path = true;
                                p.server_fetch_ms = server_fetch_ms;
                                p.server_entries_transferred = 1;
                                p.reconcile_ms = reconcile_ms;
                                p.dirs_stat = 0;
                                p.dirs_skipped = 0;
                                p.dirs_enumerated = 0;
                                p.files_stat = 1;
                                p.files_reused = 1;
                                p.total_entries = 1;
                            });
                            return Ok(CachedViewResult::Snapshot {
                                snapshot,
                                catch_up: None,
                            });
                        }
                        if live.kind != zdirstat::snapshot::EntryKind::Directory {
                            let snapshot =
                                zdirstat::scan::reconcile::single_file_snapshot(&entry.path)?;
                            let wb_started = std::time::Instant::now();
                            let mut wb_changes = vec![api::IngestChange::Put {
                                observation: live.into(),
                                coverage: zdirstat::snapshot::Coverage::Complete,
                            }];
                            if let Some(parent) = entry.path.parent()
                                && let Ok((parent_live, parent_issues)) =
                                    zdirstat::scan::reconcile::observe_single_path(parent)
                                && parent_issues.is_empty()
                                && parent_live.kind == zdirstat::snapshot::EntryKind::Directory
                            {
                                wb_changes.push(api::IngestChange::Put {
                                    observation: parent_live.into(),
                                    coverage: zdirstat::snapshot::Coverage::Complete,
                                });
                            }
                            let wb_req = api::IngestRequest::Delta {
                                scope: entry.path.clone(),
                                changes: wb_changes,
                            };
                            let wb_resp = runtime
                                .block_on(async {
                                    tokio::time::timeout(
                                        Duration::from_secs(5),
                                        client.ingest(&wb_req),
                                    )
                                    .await
                                })
                                .ok()
                                .and_then(Result::ok);
                            let wb_ms = wb_started.elapsed().as_secs_f64() * 1000.0;
                            let wb_committed = wb_resp
                                .as_ref()
                                .is_some_and(|r| r.accepted && r.committed_changes > 0);
                            let wb_entries =
                                wb_resp.as_ref().map_or(0, |r| r.committed_changes as u64);
                            zdirstat::profile::update(|p| {
                                p.mode = "server_o1_file_inflight_refresh".into();
                                p.scan_method = "indexed".into();
                                p.db_hit = true;
                                p.o1_fast_path = false;
                                p.server_fetch_ms = server_fetch_ms;
                                p.server_entries_transferred = 1;
                                p.reconcile_ms = reconcile_ms;
                                p.dirs_stat = 0;
                                p.dirs_skipped = 0;
                                p.dirs_enumerated = 0;
                                p.files_stat = 1;
                                p.files_reused = 0;
                                p.entries_updated = 1;
                                p.total_entries = 1;
                                p.writeback_attempted = true;
                                p.writeback_committed = wb_committed;
                                p.writeback_entries = wb_entries;
                                p.writeback_ms = wb_ms;
                            });
                            let catch_up = if wb_committed {
                                None
                            } else {
                                sync.watched
                                    .then(|| start_catch_up(client, target))
                                    .flatten()
                            };
                            return Ok(CachedViewResult::Snapshot { snapshot, catch_up });
                        }
                        return Ok(CachedViewResult::NeedsOpen);
                    }
                    _ => return Ok(CachedViewResult::NeedsOpen),
                }
            }
            let snapshot = zdirstat::scan::reconcile::single_entry_snapshot(entry, reference_at)?;
            zdirstat::profile::update(|p| {
                p.mode = "server_o1_file".into();
                p.scan_method = "indexed".into();
                p.db_hit = true;
                p.o1_fast_path = true;
                p.server_fetch_ms = server_fetch_ms;
                p.server_entries_transferred = 1;
                p.files_reused = 1;
                p.total_entries = 1;
            });
            Ok(CachedViewResult::Snapshot {
                snapshot,
                catch_up: None,
            })
        }
        api::CachedViewOutcome::FreshDirectory {
            layout,
            entries,
            reference_at,
            unknown_count,
            issues,
            sync: _,
        } => {
            let entries_transferred = entries.len() as u64;
            let entries_map: std::collections::HashMap<_, _> = entries
                .into_iter()
                .map(|entry| (entry.entry.id, entry))
                .collect();
            let Some(root_entry) = entries_map.get(&layout.root) else {
                return Ok(CachedViewResult::NeedsOpen);
            };
            let mut reconcile_ms = 0.0;
            let mut dirs_stat = 0u64;
            if client.is_loopback() {
                let reconcile_started = std::time::Instant::now();
                let observed =
                    zdirstat::scan::reconcile::observe_single_path(&root_entry.entry.path);
                reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0;
                dirs_stat = 1;
                match observed {
                    Ok((live, obs_issues))
                        if obs_issues.is_empty()
                            && live.kind == zdirstat::snapshot::EntryKind::Directory
                            && live.object == root_entry.entry.object
                            && live.modified_at == root_entry.entry.modified_at => {}
                    _ => {
                        // In-flight root directory mutation detected; reconcile accurately!
                        return Ok(CachedViewResult::NeedsOpen);
                    }
                }
            }
            let files_reused = root_entry.entry.descendants.files;
            zdirstat::profile::record_entry_totals(&root_entry.entry);
            zdirstat::profile::update(|p| {
                p.mode = "server_o1_dir".into();
                p.scan_method = "indexed".into();
                p.db_hit = true;
                p.o1_fast_path = true;
                p.server_fetch_ms = server_fetch_ms;
                p.server_entries_transferred = entries_transferred;
                p.reconcile_ms = reconcile_ms;
                p.dirs_stat = dirs_stat;
                p.dirs_skipped = 1;
                p.dirs_enumerated = 0;
                p.files_stat = 0;
                p.files_reused = files_reused;
            });
            let projection = zdirstat::map::PagedTreeLayout {
                layout,
                entries: entries_map,
                reference_at,
                unknown_count: unknown_count.map(|count| count as usize),
            };
            Ok(CachedViewResult::Paged {
                projection,
                issues,
                metrics,
                clip,
                catch_up: None,
            })
        }
        api::CachedViewOutcome::NeedsDelta { .. } => Ok(CachedViewResult::NeedsOpen),
        api::CachedViewOutcome::Unindexed { configured } => {
            if !configured && client.is_loopback() {
                zdirstat::profile::update(|p| {
                    p.server_fetch_ms = server_fetch_ms;
                });
                Ok(CachedViewResult::LocalFallback)
            } else {
                Ok(CachedViewResult::NeedsOpen)
            }
        }
    }
}

pub(crate) fn open(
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
            .block_on(api::direct::snapshot::load(
                &client,
                &root,
                tracker.as_ref(),
            ))
            .map(|snapshot| (snapshot, None))
            .map_err(|error| existing_direct_error(&client, error));
    }
    if client.is_loopback() && target_is_regular_file(&root, &canonical) {
        let local_started = std::time::Instant::now();
        let path = if root.is_file() { &root } else { &canonical };
        let snapshot = zdirstat::scan::reconcile::single_file_snapshot(path)?;
        let local_ms = local_started.elapsed().as_secs_f64() * 1000.0;
        zdirstat::profile::update(|p| {
            p.mode = "local_file_fallback".into();
            p.scan_method = "walk".into();
            p.db_hit = false;
            p.o1_fast_path = false;
            p.local_scan_ms = local_ms;
            p.files_stat = 1;
            p.files_reused = 0;
            p.total_entries = 1;
        });
        return Ok((snapshot, None));
    }
    let fetch_started = std::time::Instant::now();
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
    let server_fetch_ms = fetch_started.elapsed().as_secs_f64() * 1000.0;
    if let Some(snapshot) = cached.snapshot {
        let snapshot = snapshot.into_snapshot()?;
        let server_entries_transferred = snapshot.entries().len() as u64;
        if client.is_loopback()
            && let Some(sync) = cached.sync.as_ref()
            && zdirstat::scan::reconcile::can_reconcile_locally(&snapshot)
        {
            let hints = zdirstat::scan::reconcile::ReconcileHints {
                fresh: sync.fresh,
                watched: sync.watched,
                dirty_paths: &sync.dirty_paths,
                incomplete_dirs: &sync.incomplete_dirs,
            };
            let prefer_mft = crate::resolve_scan_method_mft(args, &root);
            let reconcile_started = std::time::Instant::now();
            let reconciled =
                zdirstat::scan::reconcile::reconcile_snapshot(snapshot, &hints, prefer_mft);
            let reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0;
            match reconciled {
                Ok(reconciled) => {
                    let stats = &reconciled.stats;
                    let mut wb_attempted = false;
                    let mut wb_committed = false;
                    let mut wb_entries = 0u64;
                    let mut wb_ms = 0.0;
                    let mut wb_watching = false;
                    if !stats.zero_walk_fresh && !reconciled.changes.is_empty() {
                        let changes: Vec<api::IngestChange> = reconciled
                            .changes
                            .into_iter()
                            .filter_map(Option::<api::IngestChange>::from)
                            .collect();
                        if !changes.is_empty() {
                            wb_attempted = true;
                            let wb_started = std::time::Instant::now();
                            let wb_req = api::IngestRequest::Delta {
                                scope: root.clone(),
                                changes,
                            };
                            if let Ok(Ok(resp)) = runtime.block_on(async {
                                tokio::time::timeout(
                                    Duration::from_secs(10),
                                    client.ingest(&wb_req),
                                )
                                .await
                            }) {
                                wb_committed = resp.accepted && resp.committed_changes > 0;
                                wb_entries = resp.committed_changes as u64;
                                wb_watching = resp.watching;
                            }
                            wb_ms = wb_started.elapsed().as_secs_f64() * 1000.0;
                        }
                    }
                    zdirstat::profile::update(|p| {
                        p.mode = if stats.zero_walk_fresh {
                            "server_fresh_snapshot".into()
                        } else {
                            "server_delta_reconcile".into()
                        };
                        p.scan_method = if prefer_mft && !stats.zero_walk_fresh {
                            "mft".into()
                        } else {
                            "indexed".into()
                        };
                        p.db_hit = true;
                        p.o1_fast_path = false;
                        p.server_fetch_ms += server_fetch_ms;
                        p.server_entries_transferred = server_entries_transferred;
                        p.reconcile_ms = reconcile_ms;
                        p.dirs_stat = stats.dirs_checked;
                        p.dirs_skipped = stats.dirs_skipped;
                        p.dirs_enumerated = stats.dirs_enumerated;
                        p.files_stat = stats.files_checked;
                        p.files_reused = stats.files_reused;
                        p.entries_added = stats.entries_added;
                        p.entries_updated = stats.entries_updated;
                        p.entries_removed = stats.entries_removed;
                        p.writeback_attempted = wb_attempted;
                        p.writeback_committed = wb_committed;
                        p.writeback_entries = wb_entries;
                        p.writeback_ms = wb_ms;
                    });
                    let catch_up = if stats.zero_walk_fresh || (wb_committed && wb_watching) {
                        None
                    } else {
                        start_catch_up(client, root)
                    };
                    return Ok((reconciled.snapshot, catch_up));
                }
                Err(error) => {
                    crate::process_log::diagnostic(format_args!(
                        "zdirstat local index reconciliation failed for {root:?}: {error}"
                    ));
                    return Err(error.into());
                }
            }
        }
        zdirstat::profile::update(|p| {
            p.mode = "server_snapshot".into();
            p.scan_method = "indexed".into();
            p.db_hit = true;
            p.o1_fast_path = false;
            p.server_fetch_ms += server_fetch_ms;
            p.server_entries_transferred = server_entries_transferred;
            p.files_reused = snapshot.root().descendants.files;
        });
        let catch_up = start_catch_up(client, root);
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

/// Push a locally-scanned directory snapshot back to a loopback writable index server
/// so subsequent queries hit the DB in O(1). Best-effort: never fails the CLI render.
pub(super) fn writeback_full_root_to_server(
    config: &Config,
    args: &ArgMatches,
    snapshot: &Snapshot,
) {
    const MAX_HTTP_INGEST_ENTRIES: usize = 100_000;
    if snapshot.archive().is_some()
        || snapshot.root().kind != zdirstat::snapshot::EntryKind::Directory
        || snapshot.entries().len() > MAX_HTTP_INGEST_ENTRIES
    {
        return;
    }
    let Ok(client) = client(config, args) else {
        return;
    };
    if !client.is_loopback() {
        return;
    }
    let Ok(runtime) = runtime() else {
        return;
    };
    let entries: Vec<api::IngestEntry> = zdirstat::scan::reconcile::snapshot_to_entries(snapshot)
        .into_iter()
        .map(|(observation, coverage)| api::IngestEntry {
            observation: observation.into(),
            coverage,
        })
        .collect();
    if entries.is_empty() {
        return;
    }
    let wb_started = std::time::Instant::now();
    let req = api::IngestRequest::FullRoot {
        root: snapshot.root().path.clone(),
        entries,
    };
    let resp = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(15), client.ingest(&req)).await
        })
        .ok()
        .and_then(Result::ok);
    let wb_ms = wb_started.elapsed().as_secs_f64() * 1000.0;
    let wb_committed = resp
        .as_ref()
        .is_some_and(|r| r.accepted && r.committed_changes > 0);
    let wb_entries = resp.as_ref().map_or(0, |r| r.committed_changes as u64);
    zdirstat::profile::update(|p| {
        p.writeback_attempted = true;
        p.writeback_committed = wb_committed;
        p.writeback_entries = wb_entries;
        p.writeback_ms = wb_ms;
    });
}

/// Write a locally-scanned directory snapshot back to the default local SQLite index
/// under a non-blocking [`WriterLease`] so subsequent offline `--indexed=true` runs are O(1).
pub(super) fn writeback_local_snapshot(args: &ArgMatches, snapshot: &Snapshot) {
    if snapshot.archive().is_some()
        || snapshot.root().kind != zdirstat::snapshot::EntryKind::Directory
    {
        return;
    }
    let Ok(database) = local_database(args) else {
        return;
    };
    let Ok(data_dir) = crate::index_cli::data_dir_for_index(None, Some(&database)) else {
        return;
    };
    let wb_started = std::time::Instant::now();
    let Ok((lease, db_path)) = WriterLease::acquire_for_index(&data_dir, &database) else {
        zdirstat::profile::update(|p| {
            p.writeback_attempted = true;
            p.writeback_committed = false;
            p.writeback_ms = wb_started.elapsed().as_secs_f64() * 1000.0;
        });
        return;
    };
    let committed_entries = (|| -> Result<usize, Box<dyn std::error::Error>> {
        let index = Index::open(&db_path)?;
        let root = dunce::canonicalize(&snapshot.root().path)
            .unwrap_or_else(|_| snapshot.root().path.clone());
        let read = index.read()?;
        // Race guard: do not clobber if another writer indexed this root in the meantime.
        let already_indexed = read.roots()?.into_iter().any(|existing| {
            dunce::simplified(&existing) == dunce::simplified(&root)
                || dunce::simplified(&root).starts_with(dunce::simplified(&existing))
        });
        if already_indexed {
            return Ok(0);
        }
        let expected = read.root_revision(&root)?;
        drop(read);
        let changes: Vec<zdirstat::index::Change> =
            zdirstat::scan::reconcile::snapshot_to_entries(snapshot)
                .into_iter()
                .map(|(observation, coverage)| zdirstat::index::Change::Put {
                    observation,
                    coverage,
                })
                .collect();
        let count = changes.len();
        if count == 0 {
            return Ok(0);
        }
        let update = zdirstat::index::Update::changes(root, expected, changes);
        let rev = index.commit_revision(&[update])?;
        Ok(if rev.is_some() { count } else { 0 })
    })()
    .unwrap_or(0);
    drop(lease);
    let wb_ms = wb_started.elapsed().as_secs_f64() * 1000.0;
    zdirstat::profile::update(|p| {
        p.writeback_attempted = true;
        p.writeback_committed = committed_entries > 0;
        p.writeback_entries = committed_entries as u64;
        p.writeback_ms = wb_ms;
    });
}

fn target_is_regular_file(root: &Path, canonical: &Path) -> bool {
    root.is_file() || canonical.is_file()
}

fn start_catch_up(client: Client, root: PathBuf) -> Option<CatchUp> {
    match CatchUp::start(client, root) {
        Ok(worker) => Some(worker),
        Err(error) => {
            crate::process_log::diagnostic(format_args!(
                "zdirstat cannot start indexed catch-up: {error}"
            ));
            None
        }
    }
}

pub(crate) struct CatchUp {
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

    pub(crate) fn finish(self) {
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

pub(crate) fn client(config: &Config, args: &ArgMatches) -> Result<Client, FrameError> {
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
pub(crate) fn open_existing(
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
                    api::direct::snapshot::load_existing_with_preview(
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
                api::direct::snapshot::load_existing(&client, &direct_root, tracker.as_ref()),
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

pub(crate) fn local_database(args: &ArgMatches) -> Result<PathBuf, FrameError> {
    if let Some(path) = args.get_one::<PathBuf>("index-file") {
        return Ok(crate::local_input::expand_home(path)?);
    }
    Ok(crate::index_cli::default_data_dir()?.join("index.sqlite3"))
}

/// A named index is authoritative. Otherwise prefer an existing indexed
/// scope, and use a local MFT reader only when MFT mode was selected and the
/// default database has no matching scope. Database errors remain errors.
pub(crate) fn use_local_mft(args: &ArgMatches, requested: &Path) -> Result<bool, FrameError> {
    if args.get_one::<PathBuf>("index-file").is_some() {
        return Ok(false);
    }
    let root = std::path::absolute(crate::local_input::expand_home(requested)?)?;
    if !crate::resolve_scan_method_mft(args, &root) {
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
pub(crate) fn open_local_refreshed(
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    let root = crate::local_input::resolve_directory(requested)?;
    let database = local_database(args)?;
    let parent = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (_lease, database) = WriterLease::acquire_for_index(parent, &database)?;
    let index = Index::open(&database)?;
    let unicode = progress_unicode(args);
    let mut progress = crate::local_input::ScanProgress::new(true, unicode);
    let ntfs_mft = crate::resolve_scan_method_mft(args, &root);
    let update = index.scan_with_method(&root, ntfs_mft, |event| {
        progress.observe(&event);
        std::ops::ControlFlow::Continue(())
    })?;
    index.commit_revision(&[update])?;
    let snapshot = index
        .read()?
        .snapshot(&root)?
        .ok_or("refresh produced no committed snapshot")?;
    require_refreshed_entries(snapshot)
}

pub(crate) fn open_server_refreshed(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
    mut preview: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
    cancellation: Option<Arc<std::sync::atomic::AtomicBool>>,
    skip_direct: bool,
) -> Result<Snapshot, FrameError> {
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
            Ok(snapshot) => return require_refreshed_entries(snapshot),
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
    require_refreshed_entries(snapshot)
}

#[cfg(test)]
fn open_local_existing(args: &ArgMatches, requested: &Path) -> Result<Snapshot, FrameError> {
    open_local_existing_with_preview(args, requested, None, None)
}

pub(crate) fn open_local_existing_with_preview(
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

pub(crate) fn loading(
    args: &ArgMatches,
    kind: zdirstat::loading::LoadingKind,
) -> (
    Arc<zdirstat::loading::LoadingTracker>,
    zdirstat::loading::TerminalLoading,
) {
    loading_with_cancellation(args, kind, None)
}

pub(crate) fn loading_with_cancellation(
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
    let unicode = progress_unicode(args);
    let animation = zdirstat::loading::TerminalLoading::start(tracker.clone(), true, unicode);
    (tracker, animation)
}

fn progress_unicode(args: &ArgMatches) -> bool {
    use std::io::IsTerminal;

    progress_unicode_for(
        args,
        io::stderr().is_terminal(),
        zdirstat::util::terminal::supports_utf8(),
    )
}

fn progress_unicode_for(args: &ArgMatches, is_tty: bool, supports_utf8: bool) -> bool {
    if crate::flag_is_set(args, "ascii") {
        return false;
    }
    if crate::flag_is_set(args, "utf8") {
        return true;
    }
    let explicit = args
        .try_get_one::<String>("glyphs")
        .ok()
        .flatten()
        .map(String::as_str);
    let is_default = explicit.is_none()
        || args.value_source("glyphs") == Some(clap_builder::parser::ValueSource::DefaultValue);
    if is_default
        && let Ok(raw) = std::env::var("ZDIRSTAT_GLYPHS")
        && let Some(pref) = zdirstat::config::GlyphPreference::parse(&raw)
    {
        return pref.resolve(is_tty, supports_utf8) == zdirstat::map::Glyphs::Utf8;
    }
    crate::resolve_glyphs(explicit, is_default, is_tty, supports_utf8)
        == zdirstat::map::Glyphs::Utf8
}

fn existing_direct_error(client: &Client, error: api::Error) -> FrameError {
    if matches!(error, api::Error::DirectSnapshotLimit) {
        Box::new(error)
    } else {
        connect_error(client, error).into()
    }
}

pub(crate) fn connect_error(client: &Client, error: api::Error) -> String {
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
                        if commit.roots.iter().any(|delta| delta.root == root) =>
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
            if let Some(tracker) = tracker {
                let report = |completed, total| {
                    activity.send_replace(completed);
                    if completed > 0 && Instant::now() >= deadline {
                        active_past_deadline.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    tracker.update(
                        zdirstat::loading::LoadingKind::RemoteIndexBytes,
                        completed,
                        total,
                    );
                };
                client.snapshot_with_progress(root, &report).await
            } else {
                client.snapshot(root).await
            }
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
                        sync: None,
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
                        sync: None,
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
                        sync: None,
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
                        sync: None,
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
                Some(&tracker),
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

    #[test]
    fn subcommand_indexed_args_validate_without_volumes_arg() {
        let subcommand = Command::new("tree")
            .args(subcommand_indexed_args())
            .arg(index_file_arg())
            .arg(refresh_index_arg(false));
        subcommand.clone().debug_assert();

        for args in [
            vec!["tree"],
            vec!["tree", "--indexed"],
            vec!["tree", "--indexed=true"],
            vec!["tree", "--indexed=false"],
            vec!["tree", "--indexed", "--refresh-index"],
            vec!["tree", "--server", "localhost"],
            vec!["tree", "--endpoint", "http://127.0.0.1:8118"],
            vec!["tree", "--index-file", "index.sqlite3"],
        ] {
            assert!(
                subcommand
                    .clone()
                    .try_get_matches_from(args.clone())
                    .is_ok(),
                "expected subcommand args to parse: {args:?}"
            );
        }
        for invalid in [
            vec!["tree", "--refresh-index"],
            vec![
                "tree",
                "--server",
                "localhost",
                "--index-file",
                "db.sqlite3",
            ],
            vec![
                "tree",
                "--endpoint",
                "http://127.0.0.1:8118",
                "--index-file",
                "db.sqlite3",
            ],
            vec![
                "tree",
                "--server",
                "localhost",
                "--endpoint",
                "http://127.0.0.1:8118",
            ],
        ] {
            assert!(
                subcommand
                    .clone()
                    .try_get_matches_from(invalid.clone())
                    .is_err(),
                "expected subcommand args to fail: {invalid:?}"
            );
        }

        // Root command retains the --volumes conflicts.
        crate::command().debug_assert();
        for invalid in [
            vec!["zdirstat", "--indexed", "--volumes"],
            vec!["zdirstat", "--server", "localhost", "--volumes"],
            vec!["zdirstat", "--indexed", "--refresh-index", "--volumes"],
        ] {
            assert!(
                crate::command()
                    .try_get_matches_from(invalid.clone())
                    .is_err(),
                "expected root conflict with --volumes: {invalid:?}"
            );
        }
    }

    #[test]
    fn progress_unicode_honors_auto_glyphs_on_non_utf8_ttys() {
        let default_tree = crate::tree_cli::standalone_command()
            .try_get_matches_from(["tree"])
            .unwrap();
        assert!(!progress_unicode_for(&default_tree, true, false));
        assert!(progress_unicode_for(&default_tree, true, true));
        assert!(progress_unicode_for(&default_tree, false, false));

        let auto_tree = crate::tree_cli::standalone_command()
            .try_get_matches_from(["tree", "--glyphs", "auto"])
            .unwrap();
        assert!(!progress_unicode_for(&auto_tree, true, false));
        assert!(progress_unicode_for(&auto_tree, true, true));

        let utf8_tree = crate::tree_cli::standalone_command()
            .try_get_matches_from(["tree", "--glyphs", "utf8"])
            .unwrap();
        assert!(progress_unicode_for(&utf8_tree, true, false));

        let utf8_flag_tree = crate::tree_cli::standalone_command()
            .try_get_matches_from(["tree", "--utf8"])
            .unwrap();
        assert!(progress_unicode_for(&utf8_flag_tree, true, false));

        let ascii_tree = crate::tree_cli::standalone_command()
            .try_get_matches_from(["tree", "--glyphs", "ascii"])
            .unwrap();
        assert!(!progress_unicode_for(&ascii_tree, true, true));

        let ascii_flag_tree = crate::tree_cli::standalone_command()
            .try_get_matches_from(["tree", "--ascii"])
            .unwrap();
        assert!(!progress_unicode_for(&ascii_flag_tree, true, true));
    }
}
