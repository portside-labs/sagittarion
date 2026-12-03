//! TLS over rustls, honouring [`sag_core::TlsConfig`] the way libpq reads `sslmode`.
//!
//! The same file lives in `sag-mongodb` (`crates/mongodb/src/tls.rs`); keep the two in step.

use std::io::BufReader;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sag_core::{Secrets, SslMode, TlsConfig};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// How the server certificate is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    /// Anything goes (`Require` without a CA file, `Prefer`).
    None,
    /// The chain must lead to a trusted root; the host name is not checked (`VerifyCa`, `Require` + CA).
    Chain,
    /// Chain and host name (`VerifyFull`).
    Full,
}

pub fn verify_mode(tls: &TlsConfig) -> Verify {
    match tls.mode {
        SslMode::Disable | SslMode::Prefer => Verify::None,
        SslMode::Require => {
            if tls.ca_cert.trim().is_empty() {
                Verify::None
            } else {
                Verify::Chain
            }
        }
        SslMode::VerifyCa => Verify::Chain,
        SslMode::VerifyFull => Verify::Full,
    }
}

/// Builds a rustls client configuration for `tls` (whatever its mode; callers decide whether to use TLS).
pub fn client_config(tls: &TlsConfig, secrets: &Secrets) -> anyhow::Result<Arc<ClientConfig>> {
    let provider = provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("TLS: {e}"))?;
    let verify = verify_mode(tls);
    let verifier: Arc<dyn ServerCertVerifier> = match verify {
        Verify::None => Arc::new(NoVerifier(provider.clone())),
        Verify::Chain | Verify::Full => {
            let roots = Arc::new(root_store(&tls.ca_cert)?);
            let inner = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
                .build()
                .map_err(|e| anyhow!("TLS: {e}"))?;
            if verify == Verify::Chain { Arc::new(ChainOnlyVerifier(inner)) } else { inner }
        }
    };
    let builder = builder.dangerous().with_custom_certificate_verifier(verifier);
    let config = if tls.client_cert.trim().is_empty() {
        builder.with_no_client_auth()
    } else {
        let certs = read_certs(tls.client_cert.trim())?;
        if certs.is_empty() {
            bail!("TLS: no certificate found in {}", tls.client_cert.trim());
        }
        let key_path = if tls.client_key.trim().is_empty() { tls.client_cert.trim() } else { tls.client_key.trim() };
        let key = read_key(key_path, secrets)?;
        builder.with_client_auth_cert(certs, key).map_err(|e| anyhow!("TLS client certificate: {e}"))?
    };
    Ok(Arc::new(config))
}

/// Trusted roots: the CA file when given, else the system store plus the Mozilla roots.
fn root_store(ca_file: &str) -> anyhow::Result<RootCertStore> {
    let mut store = RootCertStore::empty();
    let ca_file = ca_file.trim();
    if !ca_file.is_empty() {
        let certs = read_certs(ca_file)?;
        if certs.is_empty() {
            bail!("TLS: no certificate found in CA file {ca_file}");
        }
        let (added, _) = store.add_parsable_certificates(certs);
        if added == 0 {
            bail!("TLS: the CA file {ca_file} holds no usable certificate");
        }
    } else {
        let native = rustls_native_certs::load_native_certs();
        store.add_parsable_certificates(native.certs);
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(store)
}

/// Certificates from a PEM file, or a single DER certificate.
fn read_certs(path: &str) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let bytes = std::fs::read(path).with_context(|| format!("TLS: cannot read {path}"))?;
    if !bytes.starts_with(b"-----") && !bytes.windows(11).any(|w| w == b"-----BEGIN ") {
        return Ok(vec![CertificateDer::from(bytes)]);
    }
    let mut rd = BufReader::new(&bytes[..]);
    rustls_pemfile::certs(&mut rd)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("TLS: cannot parse certificates in {path}"))
}

fn read_key(path: &str, secrets: &Secrets) -> anyhow::Result<PrivateKeyDer<'static>> {
    let bytes = std::fs::read(path).with_context(|| format!("TLS: cannot read {path}"))?;
    if bytes.windows(9).any(|w| w == b"ENCRYPTED") {
        let hint = if secrets.key_passphrase.is_some() {
            "encrypted private keys are not supported; decrypt it first (openssl pkcs8 -in key.pem -out plain.pem)"
        } else {
            "the private key is encrypted; decrypt it first (openssl pkcs8 -in key.pem -out plain.pem)"
        };
        bail!("TLS: {path}: {hint}");
    }
    let mut rd = BufReader::new(&bytes[..]);
    match rustls_pemfile::private_key(&mut rd) {
        Ok(Some(k)) => Ok(k),
        Ok(None) => {
            // A DER key.
            PrivateKeyDer::try_from(bytes).map_err(|_| anyhow!("TLS: no private key found in {path}"))
        }
        Err(e) => Err(anyhow!("TLS: cannot parse the private key in {path}: {e}")),
    }
}

pub fn server_name(host: &str) -> anyhow::Result<ServerName<'static>> {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(h.to_string()).map_err(|e| anyhow!("TLS: invalid server name {host:?}: {e}"))
}

/// Opens a TCP connection with `TCP_NODELAY`.
pub async fn dial(host: &str, port: u16, timeout: Duration) -> anyhow::Result<TcpStream> {
    let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("timed out connecting to {host}:{port}"))?
        .with_context(|| format!("cannot connect to {host}:{port}"))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

/// TLS handshake over `tcp`, verifying (and sending SNI for) `tls_host`.
pub async fn handshake(
    tcp: TcpStream,
    config: Arc<ClientConfig>,
    tls_host: &str,
    timeout: Duration,
) -> anyhow::Result<TlsStream<TcpStream>> {
    let name = server_name(tls_host)?;
    let connector = TlsConnector::from(config);
    tokio::time::timeout(timeout, connector.connect(name, tcp))
        .await
        .map_err(|_| anyhow!("timed out during the TLS handshake with {tls_host}"))?
        .with_context(|| format!("TLS handshake with {tls_host} failed"))
}

/// For `Prefer`: whether the server at `host:port` completes a TLS handshake (certificate not checked).
pub async fn probe(host: &str, port: u16, tls_host: &str, timeout: Duration) -> bool {
    let Ok(tcp) = dial(host, port, timeout).await else { return false };
    let cfg = match ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions() {
        Ok(b) => b.dangerous().with_custom_certificate_verifier(Arc::new(NoVerifier(provider()))).with_no_client_auth(),
        Err(_) => return false,
    };
    handshake(tcp, Arc::new(cfg), tls_host, timeout).await.is_ok()
}

/// Accepts any certificate.
#[derive(Debug)]
struct NoVerifier(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Verifies the chain but not the host name (libpq `verify-ca`).
#[derive(Debug)]
struct ChainOnlyVerifier(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // webpki checks the chain before the name, so a name error means the chain was good.
        match self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp, now) {
            Ok(v) => Ok(v),
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            Err(e) => Err(e),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_map_to_verification() {
        let mut t = TlsConfig { mode: SslMode::Require, ..Default::default() };
        assert_eq!(verify_mode(&t), Verify::None);
        t.ca_cert = "/x/ca.pem".into();
        assert_eq!(verify_mode(&t), Verify::Chain);
        t.mode = SslMode::VerifyCa;
        assert_eq!(verify_mode(&t), Verify::Chain);
        t.mode = SslMode::VerifyFull;
        assert_eq!(verify_mode(&t), Verify::Full);
    }

    #[test]
    fn builds_configs_without_files() {
        for mode in [SslMode::Prefer, SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let t = TlsConfig { mode, ..Default::default() };
            client_config(&t, &Secrets::default()).unwrap();
        }
    }

    #[test]
    fn missing_ca_file_is_an_error() {
        let t = TlsConfig { mode: SslMode::VerifyFull, ca_cert: "/nonexistent/ca.pem".into(), ..Default::default() };
        let e = client_config(&t, &Secrets::default()).unwrap_err();
        assert!(format!("{e:#}").contains("cannot read"));
    }

    #[test]
    fn server_names() {
        assert!(server_name("db.example.com").is_ok());
        assert!(server_name("127.0.0.1").is_ok());
        assert!(server_name("[::1]").is_ok());
    }
}
