//! rustls client configuration from the connection's TLS settings.

use std::sync::Arc;

use anyhow::{Context, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sag_core::{SslMode, TlsConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Encrypt only.
    Nothing,
    /// The chain must lead to a trusted root; any host name.
    Chain,
    /// Chain and host name.
    Full,
}

#[derive(Debug)]
struct Verifier {
    check: Check,
    webpki: Option<Arc<WebPkiServerVerifier>>,
    /// The name the certificate must carry (the configured host, also through a tunnel).
    name: Option<ServerName<'static>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(webpki) = &self.webpki else { return Ok(ServerCertVerified::assertion()) };
        match self.check {
            Check::Nothing => Ok(ServerCertVerified::assertion()),
            Check::Chain => match webpki.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            {
                Ok(v) => Ok(v),
                Err(rustls::Error::InvalidCertificate(
                    CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
                )) => Ok(ServerCertVerified::assertion()),
                Err(e) => Err(e),
            },
            Check::Full => {
                let name = self.name.as_ref().unwrap_or(server_name);
                webpki.verify_server_cert(end_entity, intermediates, name, ocsp_response, now)
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Reads PEM certificates, or one DER certificate.
pub fn load_certs(path: &str) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let data = std::fs::read(path).with_context(|| format!("reading certificate file {path}"))?;
    let mut certs = Vec::new();
    for c in rustls_pemfile::certs(&mut data.as_slice()) {
        certs.push(c.with_context(|| format!("parsing certificate file {path}"))?);
    }
    if certs.is_empty() {
        if data.starts_with(b"-----") {
            bail!("no certificate found in {path}");
        }
        certs.push(CertificateDer::from(data));
    }
    Ok(certs)
}

fn load_key(path: &str) -> anyhow::Result<PrivateKeyDer<'static>> {
    let data = std::fs::read(path).with_context(|| format!("reading key file {path}"))?;
    if memchr::memmem::find(&data, b"ENCRYPTED PRIVATE KEY").is_some()
        || memchr::memmem::find(&data, b"Proc-Type: 4,ENCRYPTED").is_some()
    {
        bail!("the client key {path} is encrypted; encrypted keys are not supported, decrypt it first (openssl pkey)");
    }
    match rustls_pemfile::private_key(&mut data.as_slice()) {
        Ok(Some(k)) => Ok(k),
        Ok(None) if !data.starts_with(b"-----") => {
            Ok(PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(data)))
        }
        Ok(None) => bail!("no private key found in {path}"),
        Err(e) => Err(e).with_context(|| format!("parsing key file {path}")),
    }
}

/// Builds the rustls configuration for `tls`, verifying certificates against `server_name`.
pub fn client_config(tls: &TlsConfig, server_name: &str) -> anyhow::Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let has_ca = !tls.ca_cert.trim().is_empty();
    let check = match tls.mode {
        SslMode::Disable | SslMode::Prefer => Check::Nothing,
        SslMode::Require => {
            if has_ca {
                Check::Chain
            } else {
                Check::Nothing
            }
        }
        SslMode::VerifyCa => Check::Chain,
        SslMode::VerifyFull => Check::Full,
    };
    let webpki = if check == Check::Nothing {
        None
    } else {
        let mut roots = RootCertStore::empty();
        if has_ca {
            for c in load_certs(tls.ca_cert.trim())? {
                roots.add(c).context("adding the CA certificate")?;
            }
        } else {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for c in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(c);
            }
        }
        Some(
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .context("building the certificate verifier")?,
        )
    };
    let name = ServerName::try_from(server_name.trim_start_matches('[').trim_end_matches(']').to_string()).ok();
    let verifier = Arc::new(Verifier { check, webpki, name, provider: provider.clone() });
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configuring TLS")?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let cert = tls.client_cert.trim();
    let key = tls.client_key.trim();
    let config = if !cert.is_empty() && !key.is_empty() {
        builder.with_client_auth_cert(load_certs(cert)?, load_key(key)?).context("loading the client certificate")?
    } else {
        builder.with_no_client_auth()
    };
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_configs_for_every_mode() {
        for mode in SslMode::ALL {
            let tls = TlsConfig { mode, ..Default::default() };
            client_config(&tls, "db.example.com").unwrap();
            client_config(&tls, "10.1.2.3").unwrap();
        }
    }

    #[test]
    fn missing_ca_file_is_an_error() {
        let tls = TlsConfig { mode: SslMode::VerifyFull, ca_cert: "/nonexistent/ca.pem".into(), ..Default::default() };
        assert!(client_config(&tls, "h").is_err());
    }
}
