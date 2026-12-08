use std::io;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bollard::BollardRequest;
use bollard::errors::Error as BollardError;
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::http::header::{CONNECTION, CONTENT_LENGTH, HOST};
use hyper::http::uri::PathAndQuery;
use hyper::{Response, Uri};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use url::Url;

use super::context::Endpoint;
use super::engine::{DockerError, DockerErrorKind};
use super::{ssh, tls};

pub(super) const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

trait EngineStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> EngineStream for T {}

#[derive(Debug)]
pub(super) struct ResponseTooLarge;

impl std::fmt::Display for ResponseTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Docker response exceeds its byte limit")
    }
}

impl std::error::Error for ResponseTooLarge {}

// Bollard accepts Hyper's concrete Incoming body. Bound the HTTP bytes below
// Hyper so a streaming response cannot bypass the limit during collection.
struct BoundedResponse<S> {
    stream: S,
    remaining: usize,
}

impl<S: AsyncRead + Unpin> AsyncRead for BoundedResponse<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let stream = Pin::new(&mut this.stream);
        if output.remaining() <= this.remaining {
            let before = output.filled().len();
            ready!(stream.poll_read(cx, output))?;
            this.remaining -= output.filled().len() - before;
        } else {
            // Read at most one byte beyond the budget to distinguish actual
            // EOF from an oversized response. Never present artificial EOF.
            let mut scratch = [0; 8192];
            let size = this.remaining.saturating_add(1).min(scratch.len());
            let mut read = ReadBuf::new(&mut scratch[..size]);
            ready!(stream.poll_read(cx, &mut read))?;
            let bytes = read.filled();
            let Some(remaining) = this.remaining.checked_sub(bytes.len()) else {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    ResponseTooLarge,
                )));
            };
            this.remaining = remaining;
            output.put_slice(bytes);
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for BoundedResponse<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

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
        response_limit: usize,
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
        let bounded = BoundedResponse {
            stream,
            remaining: response_limit,
        };
        let (mut send, connection) = http1::handshake(TokioIo::new(bounded)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let response = send.send_request(request).await?;
        let length = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if length.is_some_and(|length| length > response_limit as u64) {
            return Err(BollardError::IOError {
                err: io::Error::new(io::ErrorKind::InvalidData, ResponseTooLarge),
            });
        }
        Ok(response)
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
