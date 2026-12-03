//! TLS options for mysql_async (rustls) from the connection's TLS settings.

use std::path::PathBuf;

use anyhow::bail;
use mysql_async::{ClientIdentity, SslOpts};
use sag_core::{SslMode, TlsConfig};

/// `None` for a plain connection. `tls_host` is the name the certificate must carry (and the SNI sent),
/// which differs from the dialled address through an SSH tunnel.
pub fn ssl_opts(tls: &TlsConfig, tls_host: &str) -> anyhow::Result<Option<SslOpts>> {
    if tls.mode == SslMode::Disable {
        return Ok(None);
    }
    let ca = tls.ca_cert.trim();
    let has_ca = !ca.is_empty();
    let mut o = SslOpts::default();
    if has_ca {
        if !std::path::Path::new(ca).exists() {
            bail!("the CA certificate file {ca} does not exist");
        }
        o = o.with_root_certs(vec![PathBuf::from(ca).into()]).with_disable_built_in_roots(true);
    }
    o = match tls.mode {
        SslMode::Disable => unreachable!(),
        // Encrypt, never verify (libpq semantics).
        SslMode::Prefer => o.with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true),
        // Chain only: verified in full first; `connect` retries with `skip_name` when only the name is wrong.
        SslMode::Require if has_ca => o,
        SslMode::Require => o.with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true),
        SslMode::VerifyCa | SslMode::VerifyFull => with_system_roots(o, has_ca),
    };
    let host = tls_host.trim().trim_start_matches('[').trim_end_matches(']');
    if !host.is_empty() {
        o = o.with_danger_tls_hostname_override(Some(host.to_string()));
    }
    let cert = tls.client_cert.trim();
    let key = tls.client_key.trim();
    if !cert.is_empty() && !key.is_empty() {
        let data = std::fs::read(key).map_err(|e| anyhow::anyhow!("reading the client key {key}: {e}"))?;
        if memchr_find(&data, b"ENCRYPTED") {
            bail!(
                "the client key {key} is encrypted; encrypted keys are not supported, decrypt it first (openssl pkey)"
            );
        }
        o = o.with_client_identity(Some(ClientIdentity::new(PathBuf::from(cert).into(), PathBuf::from(key).into())));
    } else if !cert.is_empty() || !key.is_empty() {
        bail!("a client certificate needs both the certificate and the key file");
    }
    Ok(Some(o))
}

/// Whether the mode verifies the certificate chain but not the host name (`verify-ca`, or `require` with a CA).
pub fn chain_only(tls: &TlsConfig) -> bool {
    match tls.mode {
        SslMode::VerifyCa => true,
        SslMode::Require => !tls.ca_cert.trim().is_empty(),
        _ => false,
    }
}

/// A server name containing `NotValidForName`, see [`skip_name`].
const SKIP_NAME_HOST: &str = "NotValidForName.sagittarion.invalid";

/// Verifies the chain but not the name.
///
/// mysql_async 0.37 skips the name check by looking for `NotValidForName` in the text of the certificate
/// error, which rustls (since 0.23.2x) no longer prints: it says `certificate not valid for name "<the name>"`.
/// Connecting under a server name that contains the word restores the intended behaviour. The server sees
/// it as SNI, which MySQL ignores.
pub fn skip_name(o: SslOpts) -> SslOpts {
    o.with_danger_skip_domain_validation(true).with_danger_tls_hostname_override(Some(SKIP_NAME_HOST))
}

/// Whether a connection failed only because the certificate does not name the host (its chain verified).
pub fn name_mismatch(e: &mysql_async::Error) -> bool {
    use rustls::{CertificateError, Error as TlsErr};
    matches!(
        rustls_error(e),
        Some(TlsErr::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
        ))
    )
}

/// Whether the TLS layer failed (rather than the network or the server), or the server offers no TLS.
pub fn tls_failed(e: &mysql_async::Error) -> bool {
    matches!(
        e,
        mysql_async::Error::Driver(mysql_async::DriverError::NoClientSslFlagFromServer)
            | mysql_async::Error::Io(mysql_async::IoError::Tls(_))
    ) || rustls_error(e).is_some()
}

/// The rustls error behind a connection error, if there is one.
fn rustls_error(e: &mysql_async::Error) -> Option<&rustls::Error> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(r) = err.downcast_ref::<rustls::Error>() {
            return Some(r);
        }
        // `io::Error::source` skips the wrapped error itself.
        cur = match err.downcast_ref::<std::io::Error>().and_then(|io| io.get_ref()) {
            Some(inner) => Some(inner),
            None => err.source(),
        };
    }
    None
}

/// Adds the operating system's trusted roots (the bundled Mozilla roots stay enabled too).
fn with_system_roots(o: SslOpts, has_ca: bool) -> SslOpts {
    if has_ca {
        return o;
    }
    // mysql_async refuses the whole store if one certificate does not parse; keep the ones that do.
    let certs = rustls_native_certs::load_native_certs()
        .certs
        .into_iter()
        .filter(|c| rustls::RootCertStore::empty().add(c.clone()).is_ok())
        .map(|c| c.to_vec().into())
        .collect();
    o.with_root_certs(certs)
}

fn memchr_find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        let t = |mode| TlsConfig { mode, ..Default::default() };
        assert!(ssl_opts(&t(SslMode::Disable), "h").unwrap().is_none());
        let p = ssl_opts(&t(SslMode::Prefer), "h").unwrap().unwrap();
        assert!(p.accept_invalid_certs() && p.skip_domain_validation());
        let r = ssl_opts(&t(SslMode::Require), "h").unwrap().unwrap();
        assert!(r.accept_invalid_certs());
        let ca = ssl_opts(&t(SslMode::VerifyCa), "h").unwrap().unwrap();
        assert!(!ca.accept_invalid_certs() && !ca.skip_domain_validation());
        assert!(chain_only(&t(SslMode::VerifyCa)) && !chain_only(&t(SslMode::Require)));
        let skip = skip_name(ca);
        assert!(skip.skip_domain_validation() && skip.tls_hostname_override().unwrap().contains("NotValidForName"));
        let full = ssl_opts(&t(SslMode::VerifyFull), "db.example.com").unwrap().unwrap();
        assert!(!full.accept_invalid_certs() && !full.skip_domain_validation());
        assert_eq!(full.tls_hostname_override(), Some("db.example.com"));
    }

    #[test]
    fn recognises_name_mismatches() {
        let name = rustls::pki_types::ServerName::try_from("db.example.com").unwrap();
        let tls = rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForNameContext {
            expected: name,
            presented: vec![],
        });
        let e = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other(tls)));
        assert!(name_mismatch(&e) && tls_failed(&e));
        let other = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        let e = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other(other)));
        assert!(!name_mismatch(&e) && tls_failed(&e));
        let reset = mysql_async::Error::Io(mysql_async::IoError::Io(std::io::Error::other("reset")));
        assert!(!tls_failed(&reset));
    }

    #[test]
    fn rejects_missing_files() {
        let tls = TlsConfig { mode: SslMode::VerifyFull, ca_cert: "/nonexistent/ca.pem".into(), ..Default::default() };
        assert!(ssl_opts(&tls, "h").is_err());
        let tls = TlsConfig { mode: SslMode::Require, client_cert: "/x.pem".into(), ..Default::default() };
        assert!(ssl_opts(&tls, "h").is_err());
    }
}
