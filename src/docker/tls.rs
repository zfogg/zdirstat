use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_rustls::TlsConnector;

pub(super) fn connector(directory: Option<&Path>, skip_verify: bool) -> io::Result<TlsConnector> {
    #[allow(
        deprecated,
        reason = "Use the ring provider shared with the Docker and SSH clients"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?;
    let builder = if skip_verify {
        // A Docker context can explicitly opt out of checking its server
        // certificate. The peer still signs its TLS handshake.
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(UnverifiedServer(provider)))
    } else {
        let mut roots = RootCertStore::empty();
        let ca = directory.map(|directory| directory.join("ca.pem"));
        match ca.as_deref().map(File::open).transpose() {
            Ok(Some(file)) => {
                for cert in rustls_pemfile::certs(&mut BufReader::new(file)) {
                    roots.add(cert?).map_err(io::Error::other)?;
                }
                if roots.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Docker TLS CA file is empty",
                    ));
                }
            }
            Ok(None) => {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            }
            Err(error) => return Err(error),
        }
        builder.with_root_certificates(roots)
    };

    let config = if let Some(directory) = directory {
        let cert = directory.join("cert.pem");
        let key = directory.join("key.pem");
        match (cert.try_exists()?, key.try_exists()?) {
            (false, false) => builder.with_no_client_auth(),
            _ => {
                let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(cert)?))
                    .collect::<io::Result<Vec<_>>>()?;
                let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(key)?))?
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "Docker TLS key is empty")
                    })?;
                builder
                    .with_client_auth_cert(certs, key)
                    .map_err(io::Error::other)?
            }
        }
    } else {
        builder.with_no_client_auth()
    };
    Ok(TlsConnector::from(Arc::new(config)))
}

#[derive(Debug)]
struct UnverifiedServer(Arc<CryptoProvider>);

impl ServerCertVerifier for UnverifiedServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use rcgen::{CertifiedKey, generate_simple_self_signed};
    use rustls::ServerConfig;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsAcceptor;

    use super::*;

    #[test]
    fn verifies_docker_tls_ca_and_hostname_unless_context_explicitly_skips() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let ca = dir.path().join("ca.pem");
            let CertifiedKey { cert, signing_key } =
                generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
            let unrelated = generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
            #[allow(deprecated, reason = "Match the production TLS provider")]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
                )
                .unwrap();
            let accept = TlsAcceptor::from(Arc::new(config));
            for (trusted_ca, name, skip, expected) in [
                (true, "localhost", false, true),
                (true, "wrong.example.test", false, false),
                (false, "localhost", false, false),
                (false, "localhost", true, true),
            ] {
                fs::write(
                    &ca,
                    if trusted_ca {
                        cert.pem()
                    } else {
                        unrelated.cert.pem()
                    },
                )
                .unwrap();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let connect = connector(Some(dir.path()), skip).unwrap();
                let address = listener.local_addr().unwrap();
                let accept = accept.clone();
                let server = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    accept.accept(socket).await.is_ok()
                });
                let socket = TcpStream::connect(address).await.unwrap();
                let client = tokio::time::timeout(
                    Duration::from_secs(3),
                    connect.connect(ServerName::try_from(name).unwrap(), socket),
                )
                .await
                .unwrap();
                assert_eq!(
                    client.is_ok(),
                    expected,
                    "CA match {trusted_ca}, identity {name}, skip {skip}"
                );
                assert_eq!(server.await.unwrap(), expected);
            }
        });
    }
}
