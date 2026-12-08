use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use process_wrap::std::CommandWrap;
#[cfg(windows)]
use process_wrap::std::JobObject;
#[cfg(unix)]
use process_wrap::std::ProcessGroup;
use serde::Deserialize;

const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerErrorKind {
    CliMissing,
    ContextUnavailable,
    EngineUnavailable,
    PermissionDenied,
    UnsupportedApi,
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
            DockerErrorKind::CliMissing => "Docker CLI executable was not found",
            DockerErrorKind::ContextUnavailable => "Docker context is unavailable",
            DockerErrorKind::EngineUnavailable => {
                "Docker Engine is unavailable for the selected context"
            }
            DockerErrorKind::PermissionDenied => "Docker access was denied",
            DockerErrorKind::UnsupportedApi => {
                "Docker Engine does not support an inventory API version"
            }
            DockerErrorKind::InvalidResponse => "Docker returned an invalid or oversized response",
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

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Endpoint {
    pub host: String,
    #[serde(rename = "SkipTLSVerify")]
    skip_tls_verify: bool,
}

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

/// Docker CLI and its Engine transport. The CLI resolves SSH, TCP/TLS, named
/// pipes and Unix sockets using the selected context's existing configuration.
#[derive(Debug, Clone)]
pub struct DockerCli {
    executable: OsString,
    timeout: Duration,
}

impl Default for DockerCli {
    fn default() -> Self {
        Self::new("docker")
    }
}

impl DockerCli {
    pub fn new(executable: impl Into<OsString>) -> Self {
        Self {
            executable: executable.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn run(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        operation: &'static str,
        failed: DockerErrorKind,
    ) -> Result<Vec<u8>, DockerError> {
        let started = Instant::now();
        let io_error = |_| DockerError::new(DockerErrorKind::Io, operation);
        let timed_out = || DockerError::new(DockerErrorKind::TimedOut, operation);
        let mut command = CommandWrap::with_new(&self.executable, |command| {
            command
                .args(args)
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
        });
        #[cfg(windows)]
        command.wrap(JobObject);
        #[cfg(unix)]
        command.wrap(ProcessGroup::leader());
        let mut child = command.spawn().map_err(|error| {
            DockerError::new(
                match error.kind() {
                    io::ErrorKind::NotFound => DockerErrorKind::CliMissing,
                    io::ErrorKind::PermissionDenied => DockerErrorKind::PermissionDenied,
                    _ => DockerErrorKind::Io,
                },
                operation,
            )
        })?;
        let result = (|| {
            // Keep stdin open while Docker proxies the response. Closing it
            // early can interrupt the daemon connection on Docker Desktop.
            let mut stdin = child.stdin().take();
            if let (Some(input), Some(stdin)) = (input, &mut stdin) {
                stdin
                    .write_all(input)
                    .map_err(|_| DockerError::new(failed, operation))?;
            }

            let stdout = child.stdout().take().expect("Docker stdout is piped");
            let (send, receive) = mpsc::sync_channel(1);
            thread::Builder::new()
                .spawn(move || {
                    let mut output = Vec::new();
                    let result = stdout.take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut output);
                    let _ = send.send(result.map(|_| output));
                })
                .map_err(io_error)?;

            // Wait for EOF before reaping the leader. A child may have exited
            // while an SSH helper still owns the pipe.
            let output = receive
                .recv_timeout(self.timeout.saturating_sub(started.elapsed()))
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => timed_out(),
                    mpsc::RecvTimeoutError::Disconnected => {
                        DockerError::new(DockerErrorKind::Io, operation)
                    }
                })?
                .map_err(io_error)?;
            if output.len() as u64 > MAX_RESPONSE_BYTES {
                return Err(DockerError::new(
                    DockerErrorKind::InvalidResponse,
                    operation,
                ));
            }
            let status = loop {
                if let Some(status) = child.try_wait().map_err(io_error)? {
                    break status;
                }
                let remaining = self.timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(timed_out());
                }
                thread::sleep(remaining.min(Duration::from_millis(10)));
            };
            if !status.success() {
                return Err(DockerError::new(failed, operation));
            }
            Ok(output)
        })();
        if result.is_err() {
            let _ = child.start_kill();
            let _ = thread::Builder::new().spawn(move || child.wait());
        }
        result
    }
}

impl Engine for DockerCli {
    fn context_name(&self) -> Result<String, DockerError> {
        const OPERATION: &str = "resolve Docker context";
        let data = self.run(
            &["context", "show"],
            None,
            OPERATION,
            DockerErrorKind::ContextUnavailable,
        )?;
        String::from_utf8(data)
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty() && !name.contains(['\n', '\r']))
            .ok_or_else(|| DockerError::new(DockerErrorKind::InvalidResponse, OPERATION))
    }

    fn endpoint(&self, context: &str) -> Result<Endpoint, DockerError> {
        const OPERATION: &str = "inspect Docker context";
        let data = self.run(
            &[
                "--context",
                context,
                "context",
                "inspect",
                "--format",
                "{{json .Endpoints.docker}}",
                "--",
                context,
            ],
            None,
            OPERATION,
            DockerErrorKind::ContextUnavailable,
        )?;
        let endpoint: Endpoint = decode(&data, OPERATION)?;
        if endpoint.host.is_empty() {
            return Err(DockerError::new(
                DockerErrorKind::InvalidResponse,
                OPERATION,
            ));
        }
        Ok(endpoint)
    }

    fn get(
        &self,
        context: &str,
        operation: &'static str,
        path: &str,
    ) -> Result<Vec<u8>, DockerError> {
        let request = format!("GET {path} HTTP/1.0\r\nHost: docker\r\nConnection: close\r\n\r\n");
        let response = self.run(
            &["--context", context, "system", "dial-stdio"],
            Some(request.as_bytes()),
            operation,
            DockerErrorKind::EngineUnavailable,
        )?;
        http_body(response, operation)
    }
}

fn http_body(mut response: Vec<u8>, operation: &'static str) -> Result<Vec<u8>, DockerError> {
    let invalid = || DockerError::new(DockerErrorKind::InvalidResponse, operation);
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut parsed = httparse::Response::new(&mut headers);
    let length = match parsed.parse(&response).map_err(|_| invalid())? {
        httparse::Status::Complete(length) => length,
        httparse::Status::Partial => return Err(invalid()),
    };
    if parsed.code != Some(200) {
        let kind = match parsed.code {
            Some(401 | 403) => DockerErrorKind::PermissionDenied,
            _ => DockerErrorKind::EngineUnavailable,
        };
        return Err(DockerError {
            kind,
            operation,
            http_status: parsed.code,
        });
    }

    // Docker honors HTTP/1.0 close framing. Reject any unexpected transfer
    // encoding and detect truncation when Content-Length is present.
    let mut lengths = parsed
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("Content-Length"));
    if let Some(header) = lengths.next() {
        let expected = std::str::from_utf8(header.value)
            .ok()
            .and_then(|value| value.parse::<usize>().ok());
        if expected != Some(response.len() - length) || lengths.next().is_some() {
            return Err(invalid());
        }
    }
    if parsed
        .headers
        .iter()
        .any(|header| header.name.eq_ignore_ascii_case("Transfer-Encoding"))
    {
        return Err(invalid());
    }
    Ok(response.split_off(length))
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
    use super::*;

    #[test]
    fn deadline_covers_stdout_inherited_after_cli_exits() {
        #[cfg(unix)]
        let (cli, args) = ("sh", &["-c", "sleep 6 & exit 0"][..]);
        #[cfg(windows)]
        let (cli, args) = (
            "cmd.exe",
            &[
                "/d",
                "/c",
                "start",
                "/b",
                "ping.exe",
                "-n",
                "7",
                "127.0.0.1",
            ][..],
        );

        let started = Instant::now();
        let error = DockerCli::new(cli)
            .with_timeout(Duration::from_secs(1))
            .run(
                args,
                None,
                "fake Docker CLI",
                DockerErrorKind::EngineUnavailable,
            )
            .unwrap_err();
        assert_eq!(error.kind, DockerErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(4), "{started:?}");
    }

    #[test]
    fn http_close_framing_and_errors() {
        for (response, expected) in [
            (&b"HTTP/1.0 200 OK\r\n\r\n{}"[..], Ok(b"{}".to_vec())),
            (
                b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}",
                Ok(b"{}".to_vec()),
            ),
            (
                b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\n{}",
                Err(DockerErrorKind::InvalidResponse),
            ),
            (
                b"HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
                Err(DockerErrorKind::InvalidResponse),
            ),
            (
                b"HTTP/1.0 403 Forbidden\r\n\r\nsecret",
                Err(DockerErrorKind::PermissionDenied),
            ),
            (
                b"HTTP/1.0 503 Unavailable\r\n\r\nsecret",
                Err(DockerErrorKind::EngineUnavailable),
            ),
            (
                b"HTTP/1.0 200 OK\r\n",
                Err(DockerErrorKind::InvalidResponse),
            ),
        ] {
            assert_eq!(
                http_body(response.to_vec(), "test").map_err(|error| error.kind),
                expected
            );
        }
    }
}
