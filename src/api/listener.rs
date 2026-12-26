use std::{
    fs::{self, File, OpenOptions, TryLockError},
    future::{Future, pending},
    io::{self, BufReader, Cursor},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use axum::{Router, http::HeaderValue};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use opentelemetry::{Context, trace::FutureExt};
use pkcs8::{EncryptedPrivateKeyInfoRef, der::Decode, der::SecretDocument};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use zeroize::Zeroizing;

use super::{Api, DEFAULT_PORT};
use crate::telemetry;

/// An advisory lock retained by the foreground or managed writer for its lifetime.
/// The lock file stays in place so every contender locks the same file identity.
pub struct WriterLease {
    _files: Vec<File>,
    _database: Option<File>,
}

fn create_private_directories(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn open_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

impl WriterLease {
    /// Check a stopped writer without creating a lock owned by the caller.
    /// Service control may run as root while the writer runs as another user.
    pub fn ensure_stopped(data_dir: &Path) -> io::Result<()> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(data_dir.join("writer.lock"))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => Ok(()),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("another zdirstat writer owns {data_dir:?}"),
            )),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn acquire_dir_lock(dir: &Path) -> io::Result<File> {
        create_private_directories(dir)?;
        let file = open_private_file(&dir.join("writer.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("another zdirstat writer owns {dir:?}"),
            )),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn acquire(data_dir: &Path) -> io::Result<Self> {
        let file = Self::acquire_dir_lock(data_dir)?;
        crate::index::staging::sweep_stale(data_dir);
        Ok(Self {
            _files: vec![file],
            _database: None,
        })
    }

    /// Lock both the state directory and the database's canonical parent.
    /// Writers must open the returned path, so SQLite uses one WAL path.
    pub fn acquire_for_index(data_dir: &Path, database: &Path) -> io::Result<(Self, PathBuf)> {
        create_private_directories(data_dir)?;
        let data_dir = dunce::canonicalize(data_dir)?;
        let parent = database
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        create_private_directories(parent)?;
        let parent = dunce::canonicalize(parent)?;
        let name = database.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "index file needs a filename")
        })?;
        let candidate = parent.join(name);
        let resolved = match fs::symlink_metadata(&candidate) {
            Ok(_) => dunce::canonicalize(&candidate)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => candidate.clone(),
            Err(error) => return Err(error),
        };
        let db_parent = resolved.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "index file needs a parent directory",
            )
        })?;
        let mut dirs = vec![data_dir.clone(), db_parent.to_path_buf()];
        dirs.sort();
        dirs.dedup();
        let mut files = Vec::new();
        for dir in dirs {
            files.push(Self::acquire_dir_lock(&dir)?);
        }
        let file = open_private_file(&resolved)?;
        if dunce::canonicalize(&candidate)? != resolved {
            return Err(io::Error::other(
                "index file changed while acquiring its writer lease",
            ));
        }
        if link_count(&file)? > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "index database has multiple hard links; remove the aliases before opening it",
            ));
        }
        crate::index::staging::sweep_stale_excluding(&data_dir, Some(&resolved));
        Ok((
            Self {
                _files: files,
                _database: Some(file),
            },
            resolved,
        ))
    }
}

#[cfg(unix)]
fn link_count(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

#[cfg(windows)]
fn link_count(file: &File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(info.nNumberOfLinks))
}

pub struct ListenerConfig {
    /// None selects the IPv4 loopback.
    pub ipv4: Option<Ipv4Addr>,
    /// None selects the IPv6 loopback with fallback on IPv4-only hosts.
    pub ipv6: Option<Ipv6Addr>,
    pub port: u16,
    pub tls: Option<TlsFiles>,
    pub token_file: Option<PathBuf>,
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            ipv4: None,
            ipv6: None,
            port: DEFAULT_PORT,
            tls: None,
            token_file: None,
        }
    }
}

pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub password: Option<TlsPassword>,
}

pub enum TlsPassword {
    File(PathBuf),
    Inline(Zeroizing<Vec<u8>>),
}

#[derive(Clone)]
pub(super) struct Token([u8; 32]);

impl Token {
    fn read(path: &Path) -> io::Result<Self> {
        let token = read_token(path)?;
        Ok(Self(Sha256::digest(token.as_bytes()).into()))
    }

    pub(super) fn authorizes(&self, header: Option<&HeaderValue>) -> bool {
        header
            .and_then(|header| header.as_bytes().strip_prefix(b"Bearer "))
            .is_some_and(|value| {
                bool::from(self.0.as_slice().ct_eq(Sha256::digest(value).as_slice()))
            })
    }
}

fn without_line_ending(value: &[u8]) -> &[u8] {
    value
        .strip_suffix(b"\r\n")
        .or_else(|| value.strip_suffix(b"\n"))
        .unwrap_or(value)
}

pub(super) fn read_token(path: &Path) -> io::Result<Zeroizing<String>> {
    let file = Zeroizing::new(fs::read(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("read API token file {path:?}: {error}"),
        )
    })?);
    let token = without_line_ending(&file);
    if token.is_empty() || token.len() > 4096 || !token.iter().all(u8::is_ascii_graphic) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "API token file must contain a single printable ASCII token",
        ));
    }
    Ok(Zeroizing::new(
        String::from_utf8(token.to_vec()).expect("ASCII token"),
    ))
}

pub(super) fn certificates(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let result = File::open(path)
        .and_then(|file| {
            rustls_pemfile::certs(&mut BufReader::new(file)).collect::<io::Result<Vec<_>>>()
        })
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("read TLS certificates {path:?}: {error}"),
            )
        })?;
    if result.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no PEM certificates in {path:?}"),
        ));
    }
    Ok(result)
}

impl TlsFiles {
    fn load(&self) -> io::Result<TlsAcceptor> {
        let cert = certificates(&self.cert)?;
        let keyfile = Zeroizing::new(fs::read(&self.key).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("read TLS private key {:?}: {error}", self.key),
            )
        })?);
        let key = match &self.password {
            Some(password) => {
                let file_bytes;
                let password = match password {
                    TlsPassword::File(path) => {
                        file_bytes = Zeroizing::new(fs::read(path).map_err(|error| {
                            io::Error::new(
                                error.kind(),
                                format!("read TLS password file {path:?}: {error}"),
                            )
                        })?);
                        without_line_ending(&file_bytes)
                    }
                    TlsPassword::Inline(password) => password.as_slice(),
                };
                let encrypted_key = || {
                    let (label, document) =
                        SecretDocument::from_pem(std::str::from_utf8(&keyfile).ok()?).ok()?;
                    if label != "ENCRYPTED PRIVATE KEY" {
                        return None;
                    }
                    EncryptedPrivateKeyInfoRef::from_der(document.as_bytes())
                        .ok()?
                        .decrypt(password)
                        .ok()
                };
                let key = encrypted_key().ok_or_else(|| io::Error::new(
                    io::ErrorKind::InvalidData, "cannot unlock encrypted PKCS#8 TLS key (check the key format and password)",
                ))?;
                PrivatePkcs8KeyDer::from(key.as_bytes().to_vec()).into()
            }
            None => rustls_pemfile::private_key(&mut Cursor::new(keyfile.as_slice()))
                .ok()
                .flatten()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid TLS private key or missing password for encrypted PKCS#8 key",
                    )
                })?,
        };
        tls_acceptor(cert, key)
    }
}

fn tls_acceptor(
    cert: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> io::Result<TlsAcceptor> {
    let config = ServerConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid TLS certificate and key pair: {error}"),
            )
        })?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub(super) fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(
        deprecated,
        reason = "Use the ring provider shared with the Docker and SSH clients"
    )]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(128)?;
    TcpListener::from_std(socket.into())
}

fn bind_error(address: SocketAddr, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot bind zdirstat API at {address}: {error}. Check for another instance or select a different address or port"
        ),
    )
}

fn unavailable_ipv6(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    return matches!(
        error.raw_os_error(),
        Some(libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
    );
    #[cfg(windows)]
    return matches!(error.raw_os_error(), Some(10043 | 10047)); // WSAEPROTONOSUPPORT, WSAEAFNOSUPPORT
}

impl ListenerConfig {
    /// Validate TLS and access configuration before opening either listener.
    pub async fn bind(&self, api: Api) -> io::Result<BoundApi> {
        let tls = self.tls.as_ref().map(TlsFiles::load).transpose()?;
        let token = self.token_file.as_deref().map(Token::read).transpose()?;
        let v4 = self.ipv4.unwrap_or(Ipv4Addr::LOCALHOST);
        let v6 = self.ipv6.unwrap_or(Ipv6Addr::LOCALHOST);
        if (!v4.is_loopback() || !v6.is_loopback()) && (tls.is_none() || token.is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-loopback API bindings require TLS and a bearer token file",
            ));
        }

        let address = SocketAddr::from((v4, self.port));
        let ipv4 = listen(address).map_err(|error| bind_error(address, error))?;
        let address = SocketAddr::from((v6, ipv4.local_addr()?.port()));
        let ipv6 = match listen(address) {
            Ok(listener) => Some(listener),
            Err(error) if self.ipv6.is_none() && unavailable_ipv6(&error) => None,
            Err(error) => return Err(bind_error(address, error)),
        };
        let mut addresses = vec![ipv4.local_addr()?];
        if let Some(listener) = &ipv6 {
            addresses.push(listener.local_addr()?);
        }
        Ok(BoundApi {
            routes: api.routes(token),
            api,
            ipv4,
            ipv6,
            tls,
            addresses,
        })
    }
}

pub struct BoundApi {
    api: Api,
    routes: Router,
    ipv4: TcpListener,
    ipv6: Option<TcpListener>,
    tls: Option<TlsAcceptor>,
    addresses: Vec<SocketAddr>,
}

impl BoundApi {
    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
    }

    pub fn scheme(&self) -> &'static str {
        if self.tls.is_some() { "https" } else { "http" }
    }

    pub async fn serve(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        let mut prefer_ipv6 = false;
        let result = loop {
            let incoming = tokio::select! {
                biased;
                _ = &mut shutdown => break Ok(()),
                _ = connections.join_next(), if !connections.is_empty() => continue,
                incoming = accept_fair(&self.ipv4, self.ipv6.as_ref(), prefer_ipv6) => incoming,
            };
            let (stream, _) = match incoming {
                Ok(incoming) => incoming,
                Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => continue,
                Err(error) => break Err(error),
            };
            prefer_ipv6 = !prefer_ipv6;
            if connections.len() >= 64 {
                continue;
            }
            let tls = self.tls.clone();
            let routes = self.routes.clone();
            let connection = async move {
                let _ = stream.set_nodelay(true);
                if let Some(tls) = tls {
                    if let Ok(Ok(stream)) =
                        timeout(Duration::from_secs(5), tls.accept(stream)).await
                    {
                        serve_connection(stream, routes).await;
                    }
                } else {
                    serve_connection(stream, routes).await;
                }
            };
            if telemetry::enabled() {
                // Only the request's W3C parent should connect an incoming request
                // to another trace. The service command can live for months.
                connections.spawn(connection.with_context(Context::new()));
            } else {
                connections.spawn(connection);
            }
        };
        self.api.stop();
        connections.shutdown().await;
        result
    }
}

async fn accept_fair(
    ipv4: &TcpListener,
    ipv6: Option<&TcpListener>,
    prefer_ipv6: bool,
) -> io::Result<(TcpStream, SocketAddr)> {
    tokio::select! {
        biased;
        incoming = accept_optional(ipv6), if prefer_ipv6 => incoming,
        incoming = ipv4.accept() => incoming,
        incoming = accept_optional(ipv6), if !prefer_ipv6 => incoming,
    }
}

async fn accept_optional(listener: Option<&TcpListener>) -> io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => pending().await,
    }
}

pub(super) async fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    routes: Router,
) {
    // A request and an upgraded WebSocket have separate lifetimes. Avoid keeping
    // idle HTTP connections in the bounded listener pool.
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(5))
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(routes))
        .with_upgrades()
        .await;
}

#[cfg(test)]
mod writer_lease_tests {
    use super::*;

    #[test]
    fn stopped_probe_does_not_create_a_lock_and_detects_an_active_writer() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        WriterLease::ensure_stopped(&state).unwrap();
        assert!(!state.exists());
        let lease = WriterLease::acquire(&state).unwrap();
        assert_eq!(
            WriterLease::ensure_stopped(&state).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(lease);
        WriterLease::ensure_stopped(&state).unwrap();
        assert!(state.join("writer.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn new_state_and_custom_database_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let existing = temp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        let state_parent = existing.join("state-parent");
        let state = state_parent.join("state");
        let db_parent = existing.join("database-parent");
        let database_dir = db_parent.join("database");
        let (_lease, _) =
            WriterLease::acquire_for_index(&state, &database_dir.join("index.db")).unwrap();
        for directory in [&state_parent, &state, &db_parent, &database_dir] {
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o077,
                0,
                "{directory:?}"
            );
        }
        assert_eq!(
            fs::metadata(existing).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn new_database_and_lease_files_are_private_in_existing_shared_directories() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        let database = shared.join("index.db");
        let (_lease, _) = WriterLease::acquire_for_index(&shared, &database).unwrap();
        let _index = crate::index::Index::open(&database).unwrap();
        for path in [&database, &shared.join("writer.lock")] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o077,
                0,
                "{path:?}"
            );
        }
        assert_eq!(
            fs::metadata(shared).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn shared_database_parent_excludes_other_writers_and_preserves_state_lock() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let database = temp.path().join("db").join("index.sqlite3");
        let (lease, canonical) = WriterLease::acquire_for_index(&first, &database).unwrap();
        assert_eq!(canonical, dunce::canonicalize(&database).unwrap());
        let index = crate::index::Index::open(&canonical).unwrap();
        assert_eq!(
            WriterLease::acquire(&first).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            WriterLease::acquire_for_index(&second, &database)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let independent = temp.path().join("other").join("index.sqlite3");
        let (_other, _) = WriterLease::acquire_for_index(&second, &independent).unwrap();
        drop(index);
        drop(lease);
    }

    #[test]
    fn hard_linked_databases_are_rejected_without_truncating_data() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("index.sqlite3");
        let alias = temp.path().join("alias.sqlite3");
        fs::write(&database, b"keep me").unwrap();
        fs::hard_link(&database, &alias).unwrap();
        let error = WriterLease::acquire_for_index(&temp.path().join("state"), &database)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(alias).unwrap(), b"keep me");
    }

    #[test]
    fn acquire_for_index_preserves_matching_files_in_db_parent_and_selected_db() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("state");
        let db_dir = temp.path().join("user-dbs");
        let stage_dir = crate::index::staging::staging_dir(&data_dir);
        fs::create_dir_all(&stage_dir).unwrap();
        fs::create_dir_all(&db_dir).unwrap();

        let selected_db = db_dir.join("zdirstat-scan-primary.sqlite");
        let selected_wal = db_dir.join("zdirstat-scan-primary.sqlite-wal");
        let unrelated_db = db_dir.join("zdirstat-scan-unrelated.sqlite");
        let unrelated_mft = db_dir.join("zdirstat-mft-unrelated.sqlite-journal");
        let top_level_data = data_dir.join("zdirstat-scan-user.sqlite");
        let stale_in_stage = stage_dir.join("zdirstat-scan-old.sqlite");
        let stale_mft_in_stage = stage_dir.join("zdirstat-mft-old.sqlite-wal");

        for path in [
            &selected_db,
            &selected_wal,
            &unrelated_db,
            &unrelated_mft,
            &top_level_data,
            &stale_in_stage,
            &stale_mft_in_stage,
        ] {
            fs::write(path, b"payload").unwrap();
        }

        let (lease, resolved) = WriterLease::acquire_for_index(&data_dir, &selected_db).unwrap();
        assert!(resolved.ends_with("zdirstat-scan-primary.sqlite"));
        assert!(selected_db.exists(), "selected DB must survive");
        assert!(selected_wal.exists(), "selected DB WAL must survive");
        assert!(
            unrelated_db.exists(),
            "unrelated matching DB in db_parent must survive"
        );
        assert!(
            unrelated_mft.exists(),
            "unrelated matching file in db_parent must survive"
        );
        assert!(
            top_level_data.exists(),
            "matching file directly in data_dir must survive"
        );
        assert!(
            !stale_in_stage.exists(),
            "stale scan file in staging subdir should be swept"
        );
        assert!(
            !stale_mft_in_stage.exists(),
            "stale MFT file in staging subdir should be swept"
        );
        drop(lease);
    }
}

#[cfg(test)]
mod listener_fairness_tests {
    use super::*;

    #[tokio::test]
    async fn alternates_ready_ipv4_and_ipv6_listeners() {
        let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let Ok(ipv6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await else {
            return; // IPv6 is optional when the platform has no loopback support.
        };
        let mut clients = Vec::new();
        for _ in 0..2 {
            clients.push(
                TcpStream::connect(ipv4.local_addr().unwrap())
                    .await
                    .unwrap(),
            );
            clients.push(
                TcpStream::connect(ipv6.local_addr().unwrap())
                    .await
                    .unwrap(),
            );
        }
        for prefer_ipv6 in [false, true, false, true] {
            let (_, peer) = accept_fair(&ipv4, Some(&ipv6), prefer_ipv6).await.unwrap();
            assert_eq!(peer.is_ipv6(), prefer_ipv6);
        }
        drop(clients);
    }
}
