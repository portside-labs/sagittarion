//! TLS with libpq's `sslmode` semantics, on rustls.
//!
//! * `require`: encrypt; trust any certificate, unless a CA file is given (then as `verify-ca`, as libpq).
//! * `verify-ca`: the chain must lead to the CA file (or the system roots); the host name is not checked.
//! * `verify-full`: the chain and the host name.
//!
//! Certificates and keys are read from disk on every connect, PEM or DER. An encrypted PKCS#8 client key is
//! decrypted in memory with the passphrase.

use std::sync::Arc;

use anyhow::{Context, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sag_core::{SslMode, TlsConfig};

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Reads certificates from a PEM or DER file.
pub fn load_certs(path: &str) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let path = expand_home(path);
    let data = std::fs::read(&path).with_context(|| format!("Could not read the certificate file {path}"))?;
    if looks_pem(&data) {
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut &data[..])
            .collect::<Result<_, _>>()
            .with_context(|| format!("{path} is not a valid PEM certificate file"))?;
        if certs.is_empty() {
            bail!("{path} holds no certificate");
        }
        Ok(certs)
    } else {
        Ok(vec![CertificateDer::from(data)])
    }
}

/// Reads a private key from a PEM or DER file, decrypting an encrypted PKCS#8 key with `passphrase`.
pub fn load_key(path: &str, passphrase: Option<&str>) -> anyhow::Result<PrivateKeyDer<'static>> {
    let path = expand_home(path);
    let data = std::fs::read(&path).with_context(|| format!("Could not read the key file {path}"))?;
    if looks_pem(&data) {
        let text = String::from_utf8_lossy(&data);
        if text.contains("BEGIN ENCRYPTED PRIVATE KEY") {
            let Some(pass) = passphrase.filter(|p| !p.is_empty()) else {
                bail!("The key {path} is encrypted: enter its passphrase");
            };
            let (_, der) =
                pkcs8::der::pem::decode_vec(text.trim().as_bytes()).map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
            let enc =
                pkcs8::EncryptedPrivateKeyInfo::try_from(der.as_slice()).map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
            let doc = enc.decrypt(pass).map_err(|_| anyhow::anyhow!("Wrong passphrase for the key {path}"))?;
            return Ok(PrivateKeyDer::Pkcs8(doc.as_bytes().to_vec().into()));
        }
        if text.contains("Proc-Type: 4,ENCRYPTED") {
            bail!(
                "The key {path} uses legacy OpenSSL encryption. Convert it to PKCS#8: \
                 openssl pkcs8 -topk8 -in key.pem -out key.p8.pem"
            );
        }
        rustls_pemfile::private_key(&mut &data[..])
            .with_context(|| format!("{path} is not a valid PEM key"))?
            .with_context(|| format!("{path} holds no private key"))
    } else {
        PrivateKeyDer::try_from(data).map_err(|e| anyhow::anyhow!("{path} is not a valid DER key: {e}"))
    }
}

fn looks_pem(data: &[u8]) -> bool {
    memchr::memmem::find(data, b"-----BEGIN").is_some()
}

/// `~/x` → the home directory.
pub fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return std::path::Path::new(&home).join(rest).to_string_lossy().into_owned();
    }
    path.to_string()
}

fn system_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for c in native.certs {
        let _ = roots.add(c);
    }
    if roots.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    roots
}

/// The rustls client configuration for a TLS setting.
pub fn client_config(tls: &TlsConfig, key_passphrase: Option<&str>) -> anyhow::Result<Arc<ClientConfig>> {
    let provider = provider();
    let has_ca = !tls.ca_cert.trim().is_empty();
    let roots = if has_ca {
        let mut r = RootCertStore::empty();
        for c in load_certs(tls.ca_cert.trim())? {
            r.add(c).context("The CA certificate could not be used")?;
        }
        Some(r)
    } else {
        None
    };
    let builder = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions()?;
    let verifier: Arc<dyn ServerCertVerifier> = match tls.mode {
        SslMode::Disable => bail!("TLS is disabled"),
        SslMode::Prefer | SslMode::Require if !has_ca => Arc::new(NoVerify(provider.signature_verification_algorithms)),
        SslMode::Prefer | SslMode::Require | SslMode::VerifyCa => {
            let roots = roots.unwrap_or_else(system_roots);
            let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?;
            Arc::new(ChainOnly(inner))
        }
        SslMode::VerifyFull => {
            let roots = roots.unwrap_or_else(system_roots);
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?
        }
    };
    let builder = builder.dangerous().with_custom_certificate_verifier(verifier);
    let cfg = if !tls.client_cert.trim().is_empty() {
        let certs = load_certs(tls.client_cert.trim())?;
        let key_path = if tls.client_key.trim().is_empty() { tls.client_cert.trim() } else { tls.client_key.trim() };
        let key = load_key(key_path, key_passphrase)?;
        builder.with_client_auth_cert(certs, key).context("The client certificate and key do not match")?
    } else {
        builder.with_no_client_auth()
    };
    Ok(Arc::new(cfg))
}

pub fn server_name(host: &str) -> anyhow::Result<ServerName<'static>> {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(h.to_string()).map_err(|_| anyhow::anyhow!("{host} is not a valid host name for TLS"))
}

/// Accepts any certificate, still checking handshake signatures (`sslmode=require` without a CA).
#[derive(Debug)]
struct NoVerify(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for NoVerify {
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
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// Checks the chain but not the host name (`sslmode=verify-ca`).
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp, now) {
            Ok(v) => Ok(v),
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName | rustls::CertificateError::NotValidForNameContext { .. },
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
