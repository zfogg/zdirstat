use std::{
    env,
    ffi::OsString,
    fs, io,
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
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
        self, Api, Client, ClientOverrides, Foreground, ListenerConfig, RefreshPhase, RefreshReply,
        StreamEvent, TlsFiles, TlsPassword, WriterLease,
    },
    config::Config,
    index::Index,
    snapshot::Snapshot,
    tui::FrameError,
};

const PASSWORD: &str = "tls-key-password";

pub(super) fn command() -> Command {
    Command::new("server")
        .about("Serve committed index snapshots and updates in the foreground")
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
            path_arg("data-dir").help("Directory containing index.sqlite3 and the writer lock"),
            path_arg("root").action(ArgAction::Append).help(
                "Directory clients may refresh (repeatable, defaults to the working directory)",
            ),
        ])
}

fn path_arg(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("PATH")
        .value_parser(PathBufValueParser::new())
}

pub(super) fn indexed_args() -> [Arg; 5] {
    [
        Arg::new("indexed")
            .long("indexed")
            .action(ArgAction::SetTrue)
            .conflicts_with_all(["volumes", "candidates", "index-file"])
            .help("Open a committed map from the API and request catch-up"),
        Arg::new("endpoint")
            .long("endpoint")
            .value_name("URL")
            .requires("indexed-selection")
            .conflicts_with("index-file")
            .help("Indexed API origin [default: http://127.0.0.1:8118]"),
        path_arg("api-token-file")
            .requires("indexed-selection")
            .conflicts_with("index-file")
            .help("Bearer token for the indexed API"),
        path_arg("api-ca-file")
            .requires("indexed-selection")
            .conflicts_with("index-file")
            .help("Trusted PEM CA certificates for the indexed API"),
        path_arg("api-config")
            .requires("indexed-selection")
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
            && !secret.as_encoded_bytes().starts_with(b"-")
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
        None => vec![crate::local_input::resolve_directory(Path::new("."))?],
    };
    let data_dir = match matches.get_one::<PathBuf>("data-dir") {
        Some(path) => crate::local_input::expand_home(path)?,
        None => default_data_dir()?,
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

    let _lease = WriterLease::acquire(&data_dir)
        .map_err(|error| format!("open writer data directory {data_dir:?}: {error}"))?;
    let index = Index::open(data_dir.join("index.sqlite3"))?;
    let (foreground, worker) = Foreground::new(roots);
    let api = Api::new(index.clone(), foreground.clone())?;
    runtime()?.block_on(async {
        let bound = listener.bind(api.clone()).await?;
        let mut interrupt = interrupt_signal()?;
        let worker = thread::Builder::new()
            .name("zdirstat-refresh".into())
            .spawn(move || worker.run(index, api))?;
        for address in bound.addresses() {
            println!("zdirstat API listening at {}://{address}", bound.scheme());
        }
        let result = bound.serve(async move { interrupt.wait().await }).await;
        foreground.stop();
        worker
            .join()
            .map_err(|_| "foreground refresh worker panicked")?;
        Ok(result?)
    })
}

fn default_data_dir() -> Result<PathBuf, FrameError> {
    let home = env::home_dir();
    let absolute_env = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let state = if cfg!(windows) {
        absolute_env("LOCALAPPDATA").or_else(|| home.map(|home| home.join("AppData").join("Local")))
    } else if cfg!(target_os = "macos") {
        home.map(|home| home.join("Library").join("Application Support"))
    } else {
        absolute_env("XDG_STATE_HOME")
            .or_else(|| home.map(|home| home.join(".local").join("state")))
    };
    Ok(state
        .ok_or("cannot resolve a foreground data directory; specify --data-dir")?
        .join("zdirstat")
        .join("foreground"))
}

struct Interrupt {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
}

fn interrupt_signal() -> io::Result<Interrupt> {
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
    async fn wait(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(windows)]
        self.interrupt.recv().await;
    }
}

fn runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

pub(super) fn open(
    config: &Config,
    args: &ArgMatches,
    requested: &Path,
) -> Result<Snapshot, FrameError> {
    let client = client(config, args)?;
    let path = crate::local_input::expand_home(requested)?;
    let absolute = std::path::absolute(&path)?;
    let canonical = fs::canonicalize(&absolute).unwrap_or_else(|_| absolute.clone());
    runtime()?
        .block_on(open_cached(client, absolute, canonical))
        .map_err(|error| error.into())
}

pub(super) fn client(config: &Config, args: &ArgMatches) -> Result<Client, FrameError> {
    Ok(config.api_client(
        ClientOverrides {
            endpoint: args.get_one::<String>("endpoint").cloned(),
            token_file: args.get_one::<PathBuf>("api-token-file").cloned(),
            ca_file: args.get_one::<PathBuf>("api-ca-file").cloned(),
        },
        args.get_one::<PathBuf>("api-config").map(PathBuf::as_path),
    )?)
}

fn connect_error(client: &Client, error: api::Error) -> String {
    match error {
        api::Error::Transport(_) | api::Error::Timeout | api::Error::Protocol(_) => {
            format!(
                "indexed API {}: {error}. Start zdirstat server or your installed zdirstat daemon and check the endpoint and TLS settings",
                client.endpoint()
            )
        }
        _ => format!("indexed API {}: {error}", client.endpoint()),
    }
}

async fn open_cached(
    client: Client,
    mut root: PathBuf,
    canonical: PathBuf,
) -> Result<Snapshot, String> {
    let cached = match client.snapshot(&root).await {
        Err(api::Error::Response { status: 404, .. }) if canonical != root => {
            root = canonical;
            client.snapshot(&root).await
        }
        result => result,
    }
    .map_err(|error| connect_error(&client, error))?;
    let refresh = client.refresh(&root).await;
    if let Some(snapshot) = cached.snapshot {
        match refresh {
            Ok(RefreshReply::Busy) => eprintln!("zdirstat indexed refresh is busy for {root:?}"),
            Err(error) => eprintln!("zdirstat indexed refresh for {root:?}: {error}"),
            _ => {}
        }
        return snapshot.into_snapshot().map_err(|error| error.to_string());
    }
    match refresh.map_err(|error| connect_error(&client, error))? {
        RefreshReply::Busy => {
            return Err(format!(
                "indexed refresh queue is full for {root:?}; retry later"
            ));
        }
        RefreshReply::Fresh => {
            return Err(format!(
                "API reported a fresh root without a committed snapshot for {root:?}"
            ));
        }
        _ => {}
    }

    eprintln!("zdirstat awaiting the first committed scan of {root:?}");
    let mut after = cached.watermark;
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let mut stream = client
            .subscribe(after)
            .await
            .map_err(|error| connect_error(&client, error))?;
        loop {
            let next = tokio::time::timeout_at(deadline, stream.recv())
                .await
                .map_err(|_| {
                    format!("timed out waiting for the first committed scan of {root:?}")
                })?;
            match next {
                Ok(StreamEvent::Progress { roots }) => {
                    if let Some(progress) = roots.into_iter().find(|progress| progress.root == root)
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
                        ) {
                            deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                        }
                    }
                }
                Ok(StreamEvent::Commit { commit })
                    if commit.roots.iter().any(|delta| delta.root == root) =>
                {
                    break;
                }
                Ok(StreamEvent::Resnapshot { .. })
                | Err(api::Error::Disconnected | api::Error::UnexpectedRevision { .. }) => break,
                Ok(_) | Err(api::Error::Timeout) => {}
                Err(error) => return Err(connect_error(&client, error)),
            }
        }
        let latest = client
            .snapshot(&root)
            .await
            .map_err(|error| connect_error(&client, error))?;
        if let Some(snapshot) = latest.snapshot {
            return snapshot.into_snapshot().map_err(|error| error.to_string());
        }
        after = latest.watermark;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
