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
    _file: File,
}

impl WriterLease {
    pub fn acquire(data_dir: &Path) -> io::Result<Self> {
        let mut create_dir = fs::DirBuilder::new();
        create_dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            create_dir.mode(0o700);
        }
        create_dir.create(data_dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data_dir.join("writer.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("another zdirstat writer owns {data_dir:?}"),
            )),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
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
        let result = loop {
            let incoming = tokio::select! {
                biased;
                _ = &mut shutdown => break Ok(()),
                _ = connections.join_next(), if !connections.is_empty() => continue,
                incoming = self.ipv4.accept() => incoming,
                incoming = accept_optional(self.ipv6.as_ref()) => incoming,
            };
            let (stream, _) = match incoming {
                Ok(incoming) => incoming,
                Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => continue,
                Err(error) => break Err(error),
            };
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

async fn accept_optional(listener: Option<&TcpListener>) -> io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => pending().await,
    }
}

async fn serve_connection(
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
