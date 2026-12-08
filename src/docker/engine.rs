use std::error::Error;
use std::fmt;
use std::time::Duration;

use bollard::Docker;
use bollard::errors::Error as BollardError;
use bollard::query_parameters::{ListContainersOptions, ListImagesOptions, ListVolumesOptions};
use serde::Serialize;
use tokio::runtime::{Builder, Handle, Runtime};

use super::context::{ContextStore, Endpoint};
use super::transport;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerErrorKind {
    ContextUnavailable,
    EngineUnavailable,
    PermissionDenied,
    UnsupportedApi,
    UnsupportedTransport,
    InvalidResponse,
    Incomplete,
    TimedOut,
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerError {
    pub kind: DockerErrorKind,
    pub operation: &'static str,
    pub http_status: Option<u16>,
}

impl DockerError {
    pub(super) fn new(kind: DockerErrorKind, operation: &'static str) -> Self {
        Self {
            kind,
            operation,
            http_status: None,
        }
    }
}

impl fmt::Display for DockerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.kind {
            DockerErrorKind::ContextUnavailable => "Docker context is unavailable",
            DockerErrorKind::EngineUnavailable => {
                "Docker Engine is unavailable for the selected context"
            }
            DockerErrorKind::PermissionDenied => "Docker access was denied",
            DockerErrorKind::UnsupportedApi => {
                "Docker Engine does not support an inventory API version"
            }
            DockerErrorKind::UnsupportedTransport => "unsupported Docker endpoint transport",
            DockerErrorKind::InvalidResponse => "Docker returned an invalid response",
            DockerErrorKind::Incomplete => "Docker inventory is incomplete",
            DockerErrorKind::TimedOut => "Docker did not respond before the timeout",
            DockerErrorKind::Io => "Docker I/O failed",
        };
        write!(f, "{}: {}", self.operation, reason)?;
        if let Some(status) = self.http_status {
            write!(f, " (HTTP {status})")?;
        }
        Ok(())
    }
}

impl Error for DockerError {}

pub(super) trait Engine {
    fn context_name(&self) -> Result<String, DockerError>;
    fn endpoint(&self, context: &str) -> Result<Endpoint, DockerError>;
    fn get(
        &self,
        context: &str,
        operation: &'static str,
        path: &str,
    ) -> Result<Vec<u8>, DockerError>;
}

/// Native Docker Engine access using existing Docker context configuration.
#[derive(Debug, Clone)]
pub struct DockerEngine {
    timeout: Duration,
}

impl Default for DockerEngine {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl DockerEngine {
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(super) fn run<T: Send>(
        &self,
        task: impl FnOnce(&NativeEngine) -> Result<T, DockerError> + Send,
    ) -> Result<T, DockerError> {
        let execute = || {
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| DockerError::new(DockerErrorKind::Io, "start Docker runtime"))?;
            task(&NativeEngine {
                runtime,
                store: ContextStore::from_env(),
                timeout: self.timeout,
            })
        };
        if Handle::try_current().is_ok() {
            // The caller may already be running an async service. This provider
            // is blocking, but it can never nest Tokio's block_on on that thread.
            std::thread::scope(|scope| {
                scope
                    .spawn(execute)
                    .join()
                    .expect("Docker provider panicked")
            })
        } else {
            execute()
        }
    }
}

pub(super) struct NativeEngine {
    runtime: Runtime,
    store: ContextStore,
    timeout: Duration,
}

impl Engine for NativeEngine {
    fn context_name(&self) -> Result<String, DockerError> {
        self.store.current()
    }

    fn endpoint(&self, context: &str) -> Result<Endpoint, DockerError> {
        self.store.endpoint(context)
    }

    fn get(
        &self,
        context: &str,
        operation: &'static str,
        path: &str,
    ) -> Result<Vec<u8>, DockerError> {
        let endpoint = self.endpoint(context)?;
        let connector = transport::Connector::new(endpoint, self.store.home.as_deref(), operation)?;
        let route: hyper::http::uri::PathAndQuery = path
            .parse()
            .map_err(|_| DockerError::new(DockerErrorKind::InvalidResponse, operation))?;
        let client = Docker::connect_with_custom_transport(
            move |request: bollard::BollardRequest| {
                let connector = connector.clone();
                let route = route.clone();
                async move { connector.request(request, route).await }
            },
            Some("http://docker"),
            self.timeout.as_secs().max(1),
            bollard::API_DEFAULT_VERSION,
        )
        .map_err(|error| classify(error, operation))?
        .with_timeout(self.timeout);

        let resource = if path == "/version" {
            "version"
        } else {
            path[1..]
                .split_once('/')
                .map_or("", |(_, resource)| resource)
        };
        // The selected path carries the negotiated version and repeatable df
        // filters. Bollard supplies the response model for each native request.
        self.runtime.block_on(async {
            tokio::time::timeout(self.timeout, async {
                match resource {
                    "version" => encode(client.version().await, operation),
                    "info" => encode(client.info().await, operation),
                    "containers/json?all=1&size=1" | "containers/json?all=1" => encode(
                        client
                            .list_containers(Some(ListContainersOptions {
                                all: true,
                                size: resource.ends_with("&size=1"),
                                ..Default::default()
                            }))
                            .await,
                        operation,
                    ),
                    "images/json?all=1&digests=1&manifests=1" => encode(
                        client
                            .list_images(Some(ListImagesOptions {
                                all: true,
                                digests: true,
                                manifests: true,
                                ..Default::default()
                            }))
                            .await,
                        operation,
                    ),
                    "volumes" => encode(
                        client.list_volumes(None::<ListVolumesOptions>).await,
                        operation,
                    ),
                    path if path.starts_with("system/df?type=") => {
                        encode(client.df(None).await, operation)
                    }
                    _ => Err(DockerError::new(
                        DockerErrorKind::InvalidResponse,
                        operation,
                    )),
                }
            })
            .await
            .map_err(|_| DockerError::new(DockerErrorKind::TimedOut, operation))?
        })
    }
}

fn encode<T: Serialize>(
    result: Result<T, BollardError>,
    operation: &'static str,
) -> Result<Vec<u8>, DockerError> {
    serde_json::to_vec(&result.map_err(|error| classify(error, operation))?)
        .map_err(|_| DockerError::new(DockerErrorKind::InvalidResponse, operation))
}

fn classify(error: BollardError, operation: &'static str) -> DockerError {
    let kind = match error {
        BollardError::DockerResponseServerError { status_code, .. } => {
            return DockerError {
                kind: match status_code {
                    401 | 403 => DockerErrorKind::PermissionDenied,
                    _ => DockerErrorKind::EngineUnavailable,
                },
                operation,
                http_status: Some(status_code),
            };
        }
        BollardError::RequestTimeoutError => DockerErrorKind::TimedOut,
        BollardError::IOError { err } if err.kind() == std::io::ErrorKind::PermissionDenied => {
            DockerErrorKind::PermissionDenied
        }
        BollardError::JsonDataError { .. } | BollardError::JsonSerdeError { .. } => {
            DockerErrorKind::InvalidResponse
        }
        _ => DockerErrorKind::EngineUnavailable,
    };
    DockerError::new(kind, operation)
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    operation: &'static str,
) -> Result<T, DockerError> {
    serde_json::from_slice(bytes)
        .map_err(|_| DockerError::new(DockerErrorKind::InvalidResponse, operation))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::docker::inventory;

    fn engine(listener: &TcpListener, timeout: Duration) -> NativeEngine {
        NativeEngine {
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            store: ContextStore::fixture(format!("tcp://{}", listener.local_addr().unwrap())),
            timeout,
        }
    }

    fn serve(listener: TcpListener, responses: &[(&str, &str, &str)]) {
        for &(path, status, body) in responses {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            respond(socket, path, status, body);
        }
    }

    fn respond(mut socket: impl std::io::Read + Write, path: &str, status: &str, body: &str) {
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_inventory_connects_to_a_unix_docker_socket() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("docker.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let engine = NativeEngine {
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            store: ContextStore::fixture(format!("unix://{}", path.display())),
            timeout: Duration::from_secs(3),
        };
        let server = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            respond(
                socket,
                "/version",
                "200 OK",
                r#"{"ApiVersion":"1.49","MinAPIVersion":"1.40"}"#,
            );
        });
        let data = engine
            .get("default", "read Unix fixture", "/version")
            .unwrap();
        let version: serde_json::Value = decode(&data, "read Unix fixture").unwrap();
        assert_eq!(version["ApiVersion"], "1.49");
        server.join().unwrap();
    }

    #[test]
    fn native_inventory_uses_negotiated_docker_api_and_filtered_disk_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let engine = engine(&listener, Duration::from_secs(3));
        let server = thread::spawn(move || {
            serve(
                listener,
                &[
                    (
                        "/version",
                        "200 OK",
                        r#"{"ApiVersion":"1.41","MinAPIVersion":"1.40"}"#,
                    ),
                    (
                        "/v1.41/info",
                        "200 OK",
                        r#"{"ID":"fixture","SecurityOptions":["name=rootless"]}"#,
                    ),
                    ("/v1.41/containers/json?all=1&size=1", "200 OK", "[]"),
                    (
                        "/v1.41/images/json?all=1&digests=1&manifests=1",
                        "200 OK",
                        "[]",
                    ),
                    (
                        "/v1.41/volumes",
                        "200 OK",
                        r#"{"Volumes":[],"Warnings":[]}"#,
                    ),
                    (
                        "/v1.41/system/df?type=image&type=volume",
                        "200 OK",
                        r#"{"Images":[],"Volumes":[]}"#,
                    ),
                    (
                        "/v1.41/info",
                        "200 OK",
                        r#"{"ID":"fixture","SecurityOptions":["name=rootless"]}"#,
                    ),
                ],
            )
        });
        let inventory = inventory::read(&engine, None, None).unwrap().unwrap();
        assert_eq!(inventory.context.name(), "default");
        assert_eq!(inventory.context.transport(), Some("tcp"));
        assert!(inventory.context.rootless());
        assert!(inventory.objects.is_empty());
        assert!(inventory.disk_usage_error.is_none());
        server.join().unwrap();
    }

    #[test]
    fn native_inventory_redacts_engine_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let engine = engine(&listener, Duration::from_secs(3));
        let server = thread::spawn(move || {
            serve(
                listener,
                &[(
                    "/version",
                    "403 Forbidden",
                    r#"{"message":"private endpoint token"}"#,
                )],
            )
        });
        let error = inventory::read(&engine, None, None).unwrap_err();
        assert_eq!(error.kind, DockerErrorKind::PermissionDenied);
        assert_eq!(error.http_status, Some(403));
        assert!(!format!("{error} {error:?}").contains("private endpoint token"));
        server.join().unwrap();
    }

    #[test]
    fn native_timeout_includes_an_incomplete_http_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let engine = engine(&listener, Duration::from_millis(300));
        let (stop, stopped) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            writeln!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r").unwrap();
            let _ = stopped.recv_timeout(Duration::from_secs(3));
        });
        let error = engine
            .get("default", "read fixture", "/version")
            .unwrap_err();
        assert_eq!(error.kind, DockerErrorKind::TimedOut);
        stop.send(()).unwrap();
        server.join().unwrap();
    }
}
