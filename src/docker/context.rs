use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::engine::{DockerError, DockerErrorKind};

const DEFAULT_CONTEXT: &str = "default";

#[cfg(unix)]
const DEFAULT_HOST: &str = "unix:///var/run/docker.sock";
#[cfg(windows)]
const DEFAULT_HOST: &str = "npipe:////./pipe/docker_engine";

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Endpoint {
    pub host: String,
    #[serde(rename = "SkipTLSVerify", default)]
    pub skip_tls_verify: bool,
    #[serde(skip)]
    pub tls_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(rename = "currentContext")]
    current: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContextFile {
    name: String,
    endpoints: ContextEndpoints,
}

#[derive(Deserialize)]
struct ContextEndpoints {
    docker: Endpoint,
}

pub(super) struct ContextStore {
    pub home: Option<PathBuf>,
    directory: Option<PathBuf>,
    context_override: Option<OsString>,
    host_override: Option<OsString>,
    tls: bool,
    tls_verify: bool,
    cert_path: Option<PathBuf>,
}

impl ContextStore {
    #[cfg(test)]
    pub fn fixture(host: String) -> Self {
        Self {
            home: None,
            directory: None,
            context_override: None,
            host_override: Some(host.into()),
            tls: false,
            tls_verify: false,
            cert_path: None,
        }
    }

    pub fn from_env() -> Self {
        let home = env::home_dir();
        let path = |name: &str| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let setting = |name: &str| env::var_os(name).filter(|value| !value.is_empty());
        Self {
            directory: path("DOCKER_CONFIG")
                .or_else(|| home.as_ref().map(|path| path.join(".docker"))),
            home,
            context_override: setting("DOCKER_CONTEXT"),
            host_override: setting("DOCKER_HOST"),
            tls: setting("DOCKER_TLS").is_some(),
            tls_verify: setting("DOCKER_TLS_VERIFY").is_some(),
            cert_path: path("DOCKER_CERT_PATH"),
        }
    }

    pub fn current(&self) -> Result<String, DockerError> {
        if let Some(name) = &self.context_override {
            return name
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| unavailable("read DOCKER_CONTEXT"));
        }
        if self.host_override.is_some() {
            return Ok(DEFAULT_CONTEXT.to_owned());
        }
        let Some(directory) = &self.directory else {
            return Ok(DEFAULT_CONTEXT.to_owned());
        };
        let current = match fs::read(directory.join("config.json")) {
            Ok(contents) => {
                serde_json::from_slice::<ConfigFile>(&contents)
                    .map_err(|_| unavailable("read Docker configuration"))?
                    .current
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(context_io(error, "read Docker configuration")),
        };
        Ok(current
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| DEFAULT_CONTEXT.to_owned()))
    }

    pub fn endpoint(&self, name: &str) -> Result<Endpoint, DockerError> {
        if name == DEFAULT_CONTEXT {
            let tls = self.tls || self.tls_verify;
            return Ok(Endpoint {
                host: match &self.host_override {
                    Some(host) => host
                        .to_str()
                        .ok_or_else(|| unavailable("read DOCKER_HOST"))?
                        .to_owned(),
                    None => DEFAULT_HOST.to_owned(),
                },
                skip_tls_verify: self.tls && !self.tls_verify,
                tls_dir: if tls {
                    Some(
                        self.cert_path
                            .clone()
                            .or_else(|| self.directory.clone())
                            .ok_or_else(|| unavailable("locate Docker TLS configuration"))?,
                    )
                } else {
                    None
                },
            });
        }

        let directory = self
            .directory
            .as_ref()
            .ok_or_else(|| unavailable("locate Docker context"))?;
        let key = hex::encode(Sha256::digest(name.as_bytes()));
        let metadata = directory
            .join("contexts")
            .join("meta")
            .join(&key)
            .join("meta.json");
        let raw = fs::read(metadata).map_err(|error| context_io(error, "read Docker context"))?;
        let context = serde_json::from_slice::<ContextFile>(&raw)
            .map_err(|_| unavailable("read Docker context"))?;
        if context.name != name || context.endpoints.docker.host.is_empty() {
            return Err(unavailable("read Docker context"));
        }
        let tls_dir = directory
            .join("contexts")
            .join("tls")
            .join(key)
            .join("docker");
        let mut endpoint = context.endpoints.docker;
        if tls_dir
            .try_exists()
            .map_err(|error| context_io(error, "read Docker context TLS directory"))?
        {
            endpoint.tls_dir = Some(tls_dir);
        }
        Ok(endpoint)
    }
}

fn unavailable(operation: &'static str) -> DockerError {
    DockerError::new(DockerErrorKind::ContextUnavailable, operation)
}

fn context_io(error: std::io::Error, operation: &'static str) -> DockerError {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        DockerError::new(DockerErrorKind::PermissionDenied, operation)
    } else {
        unavailable(operation)
    }
}

pub(super) fn ssh_dir(home: Option<&Path>) -> Result<PathBuf, DockerError> {
    home.map(|path| path.join(".ssh"))
        .ok_or_else(|| unavailable("locate SSH configuration"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_selection_honors_docker_environment_and_config() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path();
        let mut store = ContextStore {
            home: None,
            directory: Some(directory.to_owned()),
            context_override: None,
            host_override: None,
            tls: false,
            tls_verify: false,
            cert_path: None,
        };
        assert_eq!(store.current().unwrap(), "default");
        assert_eq!(store.endpoint("default").unwrap().host, DEFAULT_HOST);

        fs::write(
            directory.join("config.json"),
            r#"{"currentContext":"rootless"}"#,
        )
        .unwrap();
        let key = hex::encode(Sha256::digest(b"rootless"));
        let metadata = directory.join("contexts").join("meta").join(&key);
        fs::create_dir_all(&metadata).unwrap();
        fs::write(metadata.join("meta.json"), r#"{"Name":"rootless","Endpoints":{"docker":{"Host":"unix:///run/user/1000/docker.sock"}}}"#).unwrap();
        assert_eq!(store.current().unwrap(), "rootless");
        assert_eq!(
            store.endpoint("rootless").unwrap().host,
            "unix:///run/user/1000/docker.sock"
        );
        assert_eq!(
            store.endpoint("missing").err().unwrap().kind,
            DockerErrorKind::ContextUnavailable
        );

        store.host_override = Some("tcp://example.test:2376".into());
        assert_eq!(store.current().unwrap(), "default");
        assert_eq!(
            store.endpoint("default").unwrap().host,
            "tcp://example.test:2376"
        );
        store.host_override = Some("tcp://example.test:2377".into());
        assert_eq!(
            store.endpoint("default").unwrap().host,
            "tcp://example.test:2377"
        );

        store.context_override = Some("rootless".into());
        assert_eq!(store.current().unwrap(), "rootless");
        assert_eq!(
            store.endpoint("rootless").unwrap().host,
            "unix:///run/user/1000/docker.sock"
        );
    }
}
