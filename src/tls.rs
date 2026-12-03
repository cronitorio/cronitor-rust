use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};

use rustls::pki_types::ServerName;

pub(crate) struct RustlsConnector(Arc<rustls::ClientConfig>);

impl ureq::TlsConnector for RustlsConnector {
    fn connect(
        &self,
        dns_name: &str,
        mut io: Box<dyn ureq::ReadWrite>,
    ) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        // rustls rejects brackets around IPv6 literals.
        let dns_name = dns_name
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(dns_name);

        let sni = ServerName::try_from(dns_name)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid DNS name '{dns_name}': {e}"),
                )
            })?
            .to_owned();

        let mut sess = rustls::ClientConnection::new(self.0.clone(), sni)
            .map_err(|e| io::Error::other(format!("tls connection init failed: {e}")))?;

        sess.complete_io(&mut io)
            .map_err(|e| io::Error::new(e.kind(), format!("tls connection init failed: {e}")))?;

        Ok(Box::new(RustlsStream(rustls::StreamOwned::new(sess, io))))
    }
}

struct RustlsStream(rustls::StreamOwned<rustls::ClientConnection, Box<dyn ureq::ReadWrite>>);

impl ureq::ReadWrite for RustlsStream {
    fn socket(&self) -> Option<&TcpStream> {
        self.0.get_ref().socket()
    }
}

impl Read for RustlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for RustlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl fmt::Debug for RustlsStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RustlsStream").finish()
    }
}

pub(crate) fn connector() -> Arc<RustlsConnector> {
    static CONNECTOR: OnceLock<Arc<RustlsConnector>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| Arc::new(RustlsConnector(build_config())))
        .clone()
}

#[cfg(feature = "aws-lc-rs")]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

#[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
fn provider() -> rustls::crypto::CryptoProvider {
    compile_error!("cronitor-sdk needs the `aws-lc-rs` (default) or `ring` feature");
    unreachable!()
}

fn build_config() -> Arc<rustls::ClientConfig> {
    let root_store = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .expect("configured crypto provider supports TLS 1.2 and TLS 1.3")
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Arc::new(config)
}

#[cfg(all(test, feature = "aws-lc-rs"))]
mod tests {
    use super::*;

    #[test]
    fn tls_config_prefers_x25519mlkem768() {
        let connector = connector();
        assert_eq!(
            connector.0.crypto_provider().kx_groups[0].name(),
            rustls::NamedGroup::X25519MLKEM768
        );
    }
}
