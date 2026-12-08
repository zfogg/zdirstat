use std::io;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use bollard::BollardRequest;
use bollard::errors::Error as BollardError;
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::http::header::{CONNECTION, HOST};
use hyper::http::uri::PathAndQuery;
use hyper::{Response, Uri};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use url::Url;

use super::context::Endpoint;
use super::engine::{DockerError, DockerErrorKind};
use super::{ssh, tls};

trait EngineStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> EngineStream for T {}

#[derive(Clone)]
pub(super) struct Connector(Arc<Transport>);

enum Transport {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    Pipe(String),
    Tcp {
        host: String,
        port: u16,
        tls: Option<tokio_rustls::TlsConnector>,
    },
    Ssh(ssh::Configuration),
}

impl Connector {
    pub fn new(
        endpoint: Endpoint,
        home: Option<&Path>,
        operation: &'static str,
    ) -> Result<Self, DockerError> {
        let unsupported = || DockerError::new(DockerErrorKind::UnsupportedTransport, operation);
        let (scheme, address) = endpoint.host.split_once("://").ok_or_else(unsupported)?;
        let transport = match scheme {
            #[cfg(unix)]
            "unix" if address.starts_with('/') => Transport::Unix(address.into()),
            #[cfg(windows)]
            "npipe" if address.starts_with("//") || address.starts_with("\\\\") => {
                Transport::Pipe(address.replace('/', "\\"))
            }
            "ssh" => Transport::Ssh(ssh::Configuration::read(&endpoint.host, home)?),
            "tcp" | "http" | "https" => {
                let url = Url::parse(&endpoint.host).map_err(|_| unsupported())?;
                if !url.username().is_empty()
                    || url.password().is_some()
                    || !matches!(url.path(), "" | "/")
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(unsupported());
                }
                let host = url
                    .host_str()
                    .ok_or_else(unsupported)?
                    .trim_matches(['[', ']'])
                    .to_owned();
                let use_tls =
                    scheme == "https" || endpoint.tls_dir.is_some() || endpoint.skip_tls_verify;
                let tls = use_tls
                    .then(|| tls::connector(endpoint.tls_dir.as_deref(), endpoint.skip_tls_verify))
                    .transpose()
                    .map_err(|error| {
                        DockerError::new(
                            if error.kind() == io::ErrorKind::PermissionDenied {
                                DockerErrorKind::PermissionDenied
                            } else {
                                DockerErrorKind::ContextUnavailable
                            },
                            "load Docker TLS configuration",
                        )
                    })?;
                let port = url.port().unwrap_or(match scheme {
                    "http" if !use_tls => 80,
                    "https" => 443,
                    _ if use_tls => 2376,
                    _ => 2375,
                });
                Transport::Tcp { host, port, tls }
            }
            _ => return Err(unsupported()),
        };
        Ok(Self(Arc::new(transport)))
    }

    pub async fn request(
        &self,
        mut request: BollardRequest,
        path: PathAndQuery,
    ) -> Result<Response<Incoming>, BollardError> {
        let host = match self.0.as_ref() {
            Transport::Tcp { host, port, .. } if host.contains(':') => format!("[{host}]:{port}"),
            Transport::Tcp { host, port, .. } => format!("{host}:{port}"),
            _ => "docker".to_owned(),
        };
        let mut uri = hyper::http::uri::Parts::default();
        uri.path_and_query = Some(path);
        *request.uri_mut() = Uri::from_parts(uri)?;
        request.headers_mut().insert(
            HOST,
            host.parse().map_err(|_| BollardError::IOError {
                err: io::Error::new(io::ErrorKind::InvalidInput, "invalid Docker host header"),
            })?,
        );
        request
            .headers_mut()
            .insert(CONNECTION, hyper::http::HeaderValue::from_static("close"));

        let stream = self
            .connect()
            .await
            .map_err(|err| BollardError::IOError { err })?;
        let (mut send, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(send.send_request(request).await?)
    }

    async fn connect(&self) -> io::Result<Box<dyn EngineStream>> {
        match self.0.as_ref() {
            #[cfg(unix)]
            Transport::Unix(path) => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
            #[cfg(windows)]
            Transport::Pipe(path) => {
                use tokio::net::windows::named_pipe::ClientOptions;
                loop {
                    match ClientOptions::new().open(path) {
                        Ok(client) => return Ok(Box::new(client)),
                        Err(error) if error.raw_os_error() == Some(231) => {
                            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            Transport::Tcp { host, port, tls } => {
                let socket = TcpStream::connect((host.as_str(), *port)).await?;
                match tls {
                    Some(tls) => {
                        let server = rustls::pki_types::ServerName::try_from(host.clone())
                            .map_err(|_| {
                                io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    "invalid TLS server name",
                                )
                            })?;
                        Ok(Box::new(tls.connect(server, socket).await?))
                    }
                    None => Ok(Box::new(socket)),
                }
            }
            Transport::Ssh(config) => Ok(Box::new(config.connect().await?)),
        }
    }
}
