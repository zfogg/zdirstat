use std::env;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use russh::client;
use russh::keys::agent::client::AgentClient;
use russh::keys::{
    PrivateKeyWithHashAlg, PublicKeyOrCertificate, check_known_hosts_path, load_secret_key,
};
use russh::{ChannelStream, keys};
use ssh2_config::{ParseRule, SshConfig};
use url::Url;

use super::context::ssh_dir;
use super::engine::{DockerError, DockerErrorKind};

pub(super) struct Configuration {
    host: String,
    user: String,
    port: u16,
    socket: String,
    known_host: String,
    known_hosts: Vec<PathBuf>,
    identities: Vec<PathBuf>,
    agent: Option<PathBuf>,
}

impl Configuration {
    pub fn read(address: &str, home: Option<&Path>) -> Result<Self, DockerError> {
        const OPERATION: &str = "resolve Docker SSH context";
        let invalid = || DockerError::new(DockerErrorKind::ContextUnavailable, OPERATION);
        let url = Url::parse(address).map_err(|_| invalid())?;
        let alias = url.host_str().ok_or_else(invalid)?.trim_matches(['[', ']']);
        if url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
            return Err(invalid());
        }
        let ssh = ssh_dir(home)?;
        let home = home.ok_or_else(invalid)?;
        let config = match File::open(ssh.join("config")) {
            Ok(file) => SshConfig::default()
                .home_dir(home)
                .parse(&mut BufReader::new(file), ParseRule::ALLOW_UNKNOWN_FIELDS)
                .map_err(|_| invalid())?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => SshConfig::default(),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(DockerError::new(
                    DockerErrorKind::PermissionDenied,
                    OPERATION,
                ));
            }
            Err(_) => return Err(invalid()),
        };
        let params = config.query(alias);
        if params
            .proxy_command
            .as_deref()
            .is_some_and(|proxy| proxy != "none")
            || params
                .proxy_jump
                .as_ref()
                .is_some_and(|jumps| jumps.iter().any(|proxy| proxy != "none"))
        {
            return Err(DockerError::new(
                DockerErrorKind::UnsupportedTransport,
                "resolve Docker SSH proxy",
            ));
        }
        let host = params.host_name.unwrap_or_else(|| alias.to_owned());
        let user = if url.username().is_empty() {
            params
                .user
                .or_else(|| env::var("USER").ok())
                .or_else(|| env::var("USERNAME").ok())
                .filter(|user| !user.is_empty())
                .ok_or_else(invalid)?
        } else {
            percent_decode_str(url.username())
                .decode_utf8()
                .map_err(|_| invalid())?
                .into_owned()
        };
        let port = url.port().or(params.port).unwrap_or(22);
        let socket = match url.path() {
            "" | "/" => "/var/run/docker.sock".to_owned(),
            path => percent_decode_str(path)
                .decode_utf8()
                .map_err(|_| invalid())?
                .into_owned(),
        };
        let configured_files = |paths: Option<Vec<String>>, defaults: Vec<PathBuf>| {
            paths.map_or(defaults, |paths| {
                paths
                    .into_iter()
                    .filter(|path| path != "none")
                    .map(|path| expand_home(home, PathBuf::from(path)))
                    .collect()
            })
        };
        let mut known_hosts = configured_files(
            params.user_known_hosts_file,
            vec![ssh.join("known_hosts"), ssh.join("known_hosts2")],
        );
        #[cfg(unix)]
        let defaults = vec![
            "/etc/ssh/ssh_known_hosts".into(),
            "/etc/ssh/ssh_known_hosts2".into(),
        ];
        #[cfg(windows)]
        let defaults = env::var_os("PROGRAMDATA").map_or_else(Vec::new, |root| {
            vec![PathBuf::from(root).join("ssh").join("ssh_known_hosts")]
        });
        known_hosts.extend(configured_files(params.global_known_hosts_file, defaults));
        let identities = params
            .identity_file
            .unwrap_or_else(|| {
                ["id_ed25519", "id_ecdsa", "id_rsa"]
                    .into_iter()
                    .map(|file| ssh.join(file))
                    .collect()
            })
            .into_iter()
            .filter(|path| path != Path::new("none"))
            .map(|path| expand_home(home, path))
            .collect();
        let agent = if params.identities_only == Some(true) {
            None
        } else {
            match params.identity_agent.as_deref() {
                Some("none") => None,
                Some("SSH_AUTH_SOCK") | None => agent_endpoint(),
                Some(path) => Some(expand_home(home, path.into())),
            }
        };
        let known_host = params.host_key_alias.unwrap_or_else(|| host.clone());
        Ok(Self {
            host,
            user,
            port,
            socket,
            known_host,
            known_hosts,
            identities,
            agent,
        })
    }

    pub async fn connect(&self) -> io::Result<ChannelStream<client::Msg>> {
        let verifier = Verifier {
            host: self.known_host.clone(),
            port: self.port,
            files: self.known_hosts.clone(),
        };
        let config = Arc::new(client::Config::default());
        let mut client = client::connect(config, (self.host.as_str(), self.port), verifier)
            .await
            .map_err(ssh_io)?;
        let hash = client
            .best_supported_rsa_hash()
            .await
            .map_err(ssh_io)?
            .flatten();
        for path in &self.identities {
            let Ok(key) = load_secret_key(path, None) else {
                continue;
            };
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            if client
                .authenticate_publickey(&self.user, key)
                .await
                .map_err(ssh_io)?
                .success()
            {
                return self.open_socket(&client).await;
            }
        }
        if let Some(path) = &self.agent
            && let Ok(mut agent) = open_agent(path).await
            && let Ok(identities) = agent.request_identities().await
        {
            for identity in identities {
                if client
                    .authenticate_publickey_with(
                        &self.user,
                        identity.public_key().into_owned(),
                        hash,
                        &mut agent,
                    )
                    .await
                    .is_ok_and(|result| result.success())
                {
                    return self.open_socket(&client).await;
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Docker SSH authentication failed",
        ))
    }

    async fn open_socket(
        &self,
        client: &client::Handle<Verifier>,
    ) -> io::Result<ChannelStream<client::Msg>> {
        let stream = client
            .channel_open_direct_streamlocal(&self.socket)
            .await
            .map_err(ssh_io)?;
        Ok(stream.into_stream())
    }
}

fn expand_home(home: &Path, path: PathBuf) -> PathBuf {
    path.strip_prefix("~")
        .map_or_else(|_| path.clone(), |tail| home.join(tail))
}

#[cfg(unix)]
fn agent_endpoint() -> Option<PathBuf> {
    env::var_os("SSH_AUTH_SOCK").map(PathBuf::from)
}

#[cfg(windows)]
fn agent_endpoint() -> Option<PathBuf> {
    Some(
        env::var_os("SSH_AUTH_SOCK")
            .map_or_else(|| r"\\.\pipe\openssh-ssh-agent".into(), PathBuf::from),
    )
}

#[cfg(unix)]
async fn open_agent(path: &Path) -> Result<AgentClient<tokio::net::UnixStream>, keys::Error> {
    AgentClient::connect_uds(path).await
}

#[cfg(windows)]
async fn open_agent(
    path: &Path,
) -> Result<AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>, keys::Error> {
    AgentClient::connect_named_pipe(path).await
}

struct Verifier {
    host: String,
    port: u16,
    files: Vec<PathBuf>,
}

impl client::Handler for Verifier {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let mut matched = false;
        for path in &self.files {
            match check_known_hosts_path(&self.host, self.port, key, path) {
                Ok(found) => matched |= found,
                Err(keys::Error::IO(error)) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Ok(false),
            }
        }
        Ok(matched)
    }
}

fn ssh_io(error: russh::Error) -> io::Error {
    match error {
        russh::Error::IO(error) => error,
        russh::Error::UnknownKey => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Docker SSH host key is untrusted",
        ),
        _ => io::Error::other("Docker SSH connection failed"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use russh::Channel;
    use russh::keys::{Algorithm, PrivateKey, PublicKey, ssh_key};
    use russh::server::{self, Server as _};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Clone)]
    struct SshFixture(PublicKey);

    impl server::Server for SshFixture {
        type Handler = Self;

        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
            self.clone()
        }
    }

    impl server::Handler for SshFixture {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            user: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> Result<server::Auth, Self::Error> {
            Ok(if user == "dockertest" && key.public_key == &self.0 {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            })
        }

        async fn channel_open_direct_streamlocal(
            &mut self,
            channel: Channel<server::Msg>,
            socket_path: &str,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert_eq!(socket_path, "/run/user/1000/docker.sock");
            reply.accept().await;
            tokio::spawn(async move {
                let mut socket = channel.into_stream();
                let mut bytes = [0; 4];
                socket.read_exact(&mut bytes).await.unwrap();
                assert_eq!(&bytes, b"ping");
                socket.write_all(b"pong").await.unwrap();
                socket.shutdown().await.unwrap();
            });
            Ok(())
        }
    }

    #[test]
    fn native_ssh_pins_host_key_and_opens_rootless_socket() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let ssh = dir.path().join(".ssh");
            fs::create_dir(&ssh).unwrap();
            let host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let client = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            fs::write(ssh.join("id_ed25519"), client.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes()).unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let known_hosts = ssh.join("known_hosts");
            fs::write(&known_hosts, format!("[127.0.0.1]:{port} {}\n", host.public_key().to_openssh().unwrap())).unwrap();
            fs::write(ssh.join("config"), format!("Host dockertest\n  HostName 127.0.0.1\n  Port {port}\n  User dockertest\n  IdentitiesOnly yes\n")).unwrap();
            let config = Arc::new(server::Config {
                keys: vec![host],
                auth_rejection_time: Duration::ZERO,
                ..Default::default()
            });
            let mut server = SshFixture(client.public_key().clone());
            let test_server = tokio::spawn(async move { server.run_on_socket(config, &listener).await });
            let config = Configuration::read("ssh://dockertest/run/user/1000/docker.sock", Some(dir.path())).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut socket = config.connect().await.unwrap();
                socket.write_all(b"ping").await.unwrap();
                let mut response = [0; 4];
                socket.read_exact(&mut response).await.unwrap();
                assert_eq!(&response, b"pong");

                let other_host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
                fs::write(&known_hosts,
                    format!("[127.0.0.1]:{port} {}\n", other_host.public_key().to_openssh().unwrap()),
                ).unwrap();
                let error = config.connect().await.err().expect("different host key must be rejected");
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }).await.unwrap();
            test_server.abort();
        });
    }
}
