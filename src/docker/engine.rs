use std::error::Error;
use std::fmt;
use std::time::Duration;

use bollard::Docker;
use bollard::errors::Error as BollardError;
use bollard::query_parameters::{
    ListContainersOptions, ListImagesOptions, ListVolumesOptions, RemoveContainerOptions,
    RemoveImageOptions, RemoveVolumeOptions,
};
use serde::Serialize;
use tokio::runtime::{Builder, Handle, Runtime};

use super::context::{ContextStore, Endpoint};
use super::transport::{self, MAX_RESPONSE_BYTES, ResponseTooLarge};
use super::{DockerKind, DockerObjectRef};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerErrorKind {
    ContextUnavailable,
    EngineUnavailable,
    PermissionDenied,
    UnsupportedApi,
    UnsupportedTransport,
    InvalidResponse,
    ResponseTooLarge,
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
            DockerErrorKind::ResponseTooLarge => "Docker returned an oversized response",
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
                response_limit: MAX_RESPONSE_BYTES,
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
    response_limit: usize,
}

impl NativeEngine {
    fn client_for(
        &self,
        endpoint: Endpoint,
        path: &str,
        operation: &'static str,
    ) -> Result<Docker, DockerError> {
        let connector = transport::Connector::new(endpoint, self.store.home.as_deref(), operation)?;
        let route: hyper::http::uri::PathAndQuery = path
            .parse()
            .map_err(|_| DockerError::new(DockerErrorKind::InvalidResponse, operation))?;
        let response_limit = self.response_limit;
        // Keep Bollard's whole-second timeout at or above the Tokio deadline.
        let bollard_timeout = self
            .timeout
            .as_secs()
            .saturating_add(u64::from(self.timeout.subsec_nanos() != 0))
            .max(1);
        Docker::connect_with_custom_transport(
            move |request: bollard::BollardRequest| {
                let connector = connector.clone();
                let route = route.clone();
                async move { connector.request(request, route, response_limit).await }
            },
            Some("http://docker"),
            bollard_timeout,
            bollard::API_DEFAULT_VERSION,
        )
        .map_err(|error| classify(error, operation))
    }

    pub(super) fn remove(&self, selected: &DockerObjectRef, minor: u16) -> Result<(), DockerError> {
        const OPERATION: &str = "remove selected Docker object";
        let full_hash =
            |value: &str| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
        let valid = match selected.kind {
            DockerKind::Container => full_hash(&selected.id),
            DockerKind::Image => selected.id.strip_prefix("sha256:").is_some_and(full_hash),
            DockerKind::Volume => {
                selected
                    .id
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && selected.id.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
                    })
            }
        };
        if !valid {
            return Err(DockerError::new(
                DockerErrorKind::InvalidResponse,
                OPERATION,
            ));
        }
        let (resource, query) = match selected.kind {
            DockerKind::Container => ("containers", "force=false&v=false&link=false"),
            DockerKind::Image => ("images", "force=false&noprune=true"),
            DockerKind::Volume => ("volumes", "force=false"),
        };
        // IDs and names are a single URI segment. Use the endpoint that passed
        // identity and dependency checks without rereading the context file.
        let id = &selected.id;
        let route = format!("/v1.{minor}/{resource}/{id}?{query}");
        let client = self.client_for(selected.context.endpoint.clone(), &route, OPERATION)?;
        self.runtime.block_on(async {
            tokio::time::timeout(self.timeout, async {
                let result = match selected.kind {
                    DockerKind::Container => {
                        client
                            .remove_container(id, None::<RemoveContainerOptions>)
                            .await
                    }
                    DockerKind::Image => {
                        let response = client
                            .remove_image(id, None::<RemoveImageOptions>, None)
                            .await
                            .map_err(|error| classify(error, OPERATION))?;
                        if response
                            .iter()
                            .any(|event| event.deleted.as_ref() == Some(id))
                        {
                            return Ok(());
                        }
                        return Err(DockerError::new(
                            DockerErrorKind::Incomplete,
                            "verify selected Docker image was deleted",
                        ));
                    }
                    DockerKind::Volume => {
                        client.remove_volume(id, None::<RemoveVolumeOptions>).await
                    }
                };
                result.map_err(|error| classify(error, OPERATION))
            })
            .await
            .map_err(|_| DockerError::new(DockerErrorKind::TimedOut, OPERATION))?
        })
    }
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
        let client = self.client_for(self.endpoint(context)?, path, operation)?;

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
    let mut cause: Option<&(dyn Error + 'static)> = Some(match &error {
        BollardError::IOError { err } => err,
        _ => &error,
    });
    while let Some(error) = cause {
        if error.is::<ResponseTooLarge>()
            || error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .is_some_and(|inner| inner.is::<ResponseTooLarge>())
        {
            return DockerError::new(DockerErrorKind::ResponseTooLarge, operation);
        }
        cause = error.source();
    }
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
            response_limit: MAX_RESPONSE_BYTES,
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

    fn receive_request(socket: impl std::io::Read, path: &str) {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
    }

    fn respond(mut socket: impl std::io::Read + Write, path: &str, status: &str, body: &str) {
        receive_request(&mut socket, path);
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
            response_limit: MAX_RESPONSE_BYTES,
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
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            receive_request(&mut socket, "/version");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
                .unwrap();
            let _ = stopped.recv_timeout(Duration::from_secs(3));
        });
        let result = engine.get("default", "read fixture", "/version");
        stop.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result.unwrap_err().kind, DockerErrorKind::TimedOut);
    }

    #[test]
    fn native_transport_rejects_an_oversized_content_length_before_waiting_for_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut engine = engine(&listener, Duration::from_secs(1));
        engine.response_limit = 512;
        let (stop, stopped) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            receive_request(&mut socket, "/version");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 513\r\n\r\n")
                .unwrap();
            let _ = stopped.recv_timeout(Duration::from_secs(3));
        });
        let result = engine.get("default", "read fixture", "/version");
        stop.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result.unwrap_err().kind, DockerErrorKind::ResponseTooLarge);
    }

    #[test]
    fn native_transport_enforces_a_cumulative_chunked_response_limit() {
        const PATH: &str = "/v1.49/containers/json?all=1&size=1";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut engine = engine(&listener, Duration::from_secs(3));
        let mut within_limit =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[]\r\n".to_vec();
        let chunk = format!("80\r\n{}\r\n", " ".repeat(128));
        within_limit.extend_from_slice(chunk.as_bytes());
        let mut oversized = within_limit.clone();
        // The array alone is valid JSON, and neither individual chunk exceeds
        // the limit. Returning a prefix as EOF would accept a partial response.
        oversized.extend_from_slice(chunk.as_bytes());
        for reply in [&mut within_limit, &mut oversized] {
            reply.extend_from_slice(b"0\r\n\r\n");
        }
        engine.response_limit = within_limit.len();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            receive_request(&mut socket, PATH);
            socket.write_all(&within_limit).unwrap();
            drop(socket);

            let (socket, _) = listener.accept().unwrap();
            respond(
                socket,
                "/version",
                "200 OK",
                r#"{"ApiVersion":"1.49","MinAPIVersion":"1.40"}"#,
            );
            let (socket, _) = listener.accept().unwrap();
            respond(socket, "/v1.49/info", "200 OK", r#"{"ID":"fixture"}"#);
            let (mut socket, _) = listener.accept().unwrap();
            receive_request(&mut socket, PATH);
            socket.write_all(&oversized).unwrap();
        });
        assert_eq!(engine.get("default", "read fixture", PATH).unwrap(), b"[]");
        let error = inventory::read(&engine, None, None).unwrap_err();
        assert_eq!(error.kind, DockerErrorKind::ResponseTooLarge);
        assert_eq!(error.operation, "list Docker containers");
        server.join().unwrap();
    }
}
