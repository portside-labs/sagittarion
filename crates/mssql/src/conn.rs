//! Opening TDS connections: TLS settings, authentication, named instances and Azure redirects.

use std::time::Duration;

use anyhow::Context as _;
use sag_core::{ConnectionConfig, NetTarget, SslMode, opt};
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, SqlBrowser};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

pub type Conn = Client<Compat<TcpStream>>;

/// Everything needed to open (and re-open) a connection.
#[derive(Clone)]
pub struct Spec {
    pub config: Config,
    pub host: String,
    pub port: u16,
    /// Resolve the port of a named instance through SQL Browser (UDP 1434).
    pub browser: bool,
    pub tunneled: bool,
    pub connect_timeout: Duration,
    /// How the server certificate is treated, for the status bar.
    pub tls_label: String,
}

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Builds the tiberius configuration from the app's connection settings.
pub fn build_spec(cfg: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Spec> {
    let mut c = Config::new();
    c.host(&target.host);
    let port = if target.port == 0 { 1433 } else { target.port };
    let instance = cfg.option(opt::INSTANCE).trim().to_string();
    // A named instance is found through SQL Browser unless a specific port was given, or the connection is
    // tunneled (UDP does not go through the SSH tunnel: forward the instance's TCP port instead).
    let browser = !instance.is_empty() && !target.is_tunneled() && port == 1433;
    if browser {
        c.instance_name(&instance);
    } else {
        c.port(port);
    }
    if !cfg.database.trim().is_empty() {
        c.database(cfg.database.trim());
    }
    c.application_name("Sagittarion");
    // Queries may run for hours; cancelling is the user's call.
    c.command_timeout(None);

    let password = cfg.secrets.password.clone().unwrap_or_default();
    let token = cfg.secrets.token.clone().filter(|t| !t.trim().is_empty());
    let auth = cfg.option(opt::AUTH).to_ascii_lowercase();
    match token {
        // An Entra ID (Azure AD) access token.
        Some(t) if password.is_empty() || matches!(auth.as_str(), "aad" | "token" | "entra") => {
            c.authentication(AuthMethod::aad_token(t.trim()))
        }
        _ => c.authentication(AuthMethod::sql_server(&cfg.user, &password)),
    }

    let mut extra = Extra::parse(cfg.option(opt::EXTRA));
    let mut timeout = DEFAULT_CONNECT_TIMEOUT;
    if let Some(t) = extra.connect_timeout {
        timeout = t;
        c.handshake_timeout(Some(t));
    }

    // TLS. SQL Server encrypts at least the login in every mode; `Disable` encrypts only that.
    let ca = cfg.tls.ca_cert.trim();
    let trust = cfg.option_bool(opt::TRUST_CERT) || extra.trust_cert.unwrap_or(false);
    let (level, verify) = match cfg.tls.mode {
        SslMode::Disable => (EncryptionLevel::Off, Verify::Trust),
        // As libpq: `Prefer` and `Require` do not check the certificate, unless a CA file is given.
        SslMode::Prefer => (EncryptionLevel::On, if !ca.is_empty() && !trust { Verify::Ca } else { Verify::Trust }),
        SslMode::Require => {
            (EncryptionLevel::Required, if !ca.is_empty() && !trust { Verify::Ca } else { Verify::Trust })
        }
        SslMode::VerifyCa | SslMode::VerifyFull => {
            (EncryptionLevel::Required, if ca.is_empty() { Verify::System } else { Verify::Ca })
        }
    };
    let level = if extra.strict { EncryptionLevel::Strict } else { level };
    c.encryption(level);
    let host_in_cert = extra.host_in_certificate.take().unwrap_or_else(|| target.tls_host.clone());
    c.hostname_in_certificate(&host_in_cert);
    let tls_label = match verify {
        Verify::Trust => {
            c.trust_cert();
            "server certificate trusted"
        }
        Verify::Ca => {
            anyhow::ensure!(std::path::Path::new(ca).exists(), "CA certificate file not found: {ca}");
            c.trust_cert_ca(ca);
            "verified with the CA file"
        }
        Verify::System => "verified with the system roots",
    };
    let tls_label = match level {
        EncryptionLevel::Off => "login only".to_string(),
        EncryptionLevel::Strict => format!("TDS 8.0 strict, {tls_label}"),
        _ => tls_label.to_string(),
    };
    let (cert, key) = (cfg.tls.client_cert.trim(), cfg.tls.client_key.trim());
    if !cert.is_empty() && !key.is_empty() {
        c.client_certificate(cert, key);
    }

    if extra.read_only_intent {
        c.readonly(true);
    }
    if let Some(name) = extra.application_name.take() {
        c.application_name(name);
    }
    if let Some(name) = extra.workstation.take() {
        c.client_name(name);
    }
    if let Some(size) = extra.packet_size {
        c.packet_size(size);
    }
    if extra.multi_subnet_failover {
        c.multi_subnet_failover(true);
    }

    Ok(Spec {
        config: c,
        host: target.host.clone(),
        port,
        browser,
        tunneled: target.is_tunneled(),
        connect_timeout: timeout,
        tls_label,
    })
}

enum Verify {
    Trust,
    Ca,
    System,
}

/// `Key=Value;…` settings from the "extra" field, ADO.NET style.
#[derive(Debug, Default, PartialEq)]
pub struct Extra {
    pub read_only_intent: bool,
    pub application_name: Option<String>,
    pub workstation: Option<String>,
    pub strict: bool,
    pub trust_cert: Option<bool>,
    pub host_in_certificate: Option<String>,
    pub packet_size: Option<u32>,
    pub connect_timeout: Option<Duration>,
    pub multi_subnet_failover: bool,
}

impl Extra {
    pub fn parse(s: &str) -> Extra {
        let mut e = Extra::default();
        for part in s.split(';') {
            let Some((k, v)) = part.split_once('=') else { continue };
            let key: String = k.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
            let v = v.trim();
            let yes = matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "on");
            match key.as_str() {
                "applicationintent" => e.read_only_intent = v.eq_ignore_ascii_case("readonly"),
                "applicationname" | "app" => e.application_name = Some(v.to_string()),
                "workstationid" | "wsid" => e.workstation = Some(v.to_string()),
                "encrypt" => e.strict = v.eq_ignore_ascii_case("strict"),
                "trustservercertificate" => e.trust_cert = Some(yes),
                "hostnameincertificate" | "servercertificatehostname" => e.host_in_certificate = Some(v.to_string()),
                "packetsize" => e.packet_size = v.parse().ok(),
                "connecttimeout" | "connectiontimeout" | "timeout" | "logintimeout" => {
                    e.connect_timeout = v.parse::<u64>().ok().filter(|s| *s > 0).map(Duration::from_secs)
                }
                "multisubnetfailover" => e.multi_subnet_failover = yes,
                _ => tracing::debug!("ignoring unknown SQL Server setting {k:?}"),
            }
        }
        e
    }
}

/// Opens a connection, following an Azure SQL gateway redirect.
pub async fn open(spec: &Spec) -> anyhow::Result<Conn> {
    // tiberius' rustls backend uses the process-wide provider when one is installed (else aws-lc-rs); use ring
    // like the rest of the app.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut config = spec.config.clone();
    let (mut host, mut port, mut browser) = (spec.host.clone(), spec.port, spec.browser);
    for _ in 0..3 {
        let tcp = if browser {
            tokio::time::timeout(spec.connect_timeout, TcpStream::connect_named(&config))
                .await
                .map_err(|_| anyhow::anyhow!("Timed out finding the instance through SQL Browser on {host}"))?
                .map_err(|e| {
                    anyhow::anyhow!("Could not find the instance through SQL Browser on {host} (UDP 1434): {e}")
                })?
        } else {
            tokio::time::timeout(spec.connect_timeout, TcpStream::connect((host.as_str(), port)))
                .await
                .map_err(|_| anyhow::anyhow!("Timed out connecting to {host}:{port}"))?
                .with_context(|| format!("Could not connect to {host}:{port}"))?
        };
        tcp.set_nodelay(true)?;
        match Client::connect(config.clone(), tcp.compat_write()).await {
            Ok(c) => return Ok(c),
            Err(tiberius::error::Error::Routing { host: h, port: p }) => {
                anyhow::ensure!(
                    !spec.tunneled,
                    "The server redirected the connection to {h}:{p}, which the SSH tunnel cannot reach. Use the \
                     Proxy connection policy on Azure SQL."
                );
                tracing::debug!("SQL Server redirected the connection to {h}:{p}");
                config.host(&h);
                config.port(p);
                config.hostname_in_certificate(&h);
                (host, port, browser) = (h, p, false);
            }
            Err(e) => return Err(crate::sql::map_error(e, "")),
        }
    }
    anyhow::bail!("Too many redirects connecting to SQL Server")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag_core::DbKind;

    #[test]
    fn parses_extra_settings() {
        let e = Extra::parse(
            "ApplicationIntent=ReadOnly; Application Name = My App;Encrypt=Strict;Packet Size=8192;Connect Timeout=5;\
             MultiSubnetFailover=True;bogus;TrustServerCertificate=yes",
        );
        assert!(e.read_only_intent);
        assert_eq!(e.application_name.as_deref(), Some("My App"));
        assert!(e.strict);
        assert_eq!(e.packet_size, Some(8192));
        assert_eq!(e.connect_timeout, Some(Duration::from_secs(5)));
        assert!(e.multi_subnet_failover);
        assert_eq!(e.trust_cert, Some(true));
        assert_eq!(Extra::parse(""), Extra::default());
    }

    #[test]
    fn named_instances_use_sql_browser_only_when_direct() {
        let mut cfg = ConnectionConfig::new(DbKind::SqlServer);
        cfg.host = "db.example.com".into();
        cfg.set_option(opt::INSTANCE, "SQLEXPRESS");
        let spec = build_spec(&cfg, &NetTarget::direct(&cfg)).unwrap();
        assert!(spec.browser);
        assert_eq!(spec.config.get_addr(), "db.example.com:1434");
        let spec = build_spec(&cfg, &NetTarget::tunneled(&cfg, 40000)).unwrap();
        assert!(!spec.browser);
        assert_eq!(spec.config.get_addr(), "127.0.0.1:40000");
        cfg.port = 1500;
        let spec = build_spec(&cfg, &NetTarget::direct(&cfg)).unwrap();
        assert!(!spec.browser);
        assert_eq!(spec.port, 1500);
    }

    #[test]
    fn tls_modes() {
        let mut cfg = ConnectionConfig::new(DbKind::SqlServer);
        cfg.host = "db".into();
        for mode in SslMode::ALL {
            cfg.tls.mode = mode;
            let spec = build_spec(&cfg, &NetTarget::direct(&cfg)).unwrap();
            let expect = match mode {
                SslMode::Disable => "login only",
                SslMode::Prefer | SslMode::Require => "server certificate trusted",
                _ => "verified with the system roots",
            };
            assert_eq!(spec.tls_label, expect, "{mode:?}");
        }
        cfg.tls.mode = SslMode::VerifyFull;
        cfg.tls.ca_cert = "/nonexistent/ca.pem".into();
        assert!(build_spec(&cfg, &NetTarget::direct(&cfg)).is_err());
    }
}
