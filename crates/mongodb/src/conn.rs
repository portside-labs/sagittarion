//! Client options from a [`ConnectionConfig`]: connection string or fields, SSH tunnel, TLS.
//!
//! The driver's own TLS (rustls) checks the certificate against the host name it dials and offers no way to
//! verify the chain only, so two cases go through a local TLS forwarder instead: a tunneled connection
//! (the driver dials `127.0.0.1` but the certificate names the real host) and `VerifyCa`. The forwarder
//! listens on `127.0.0.1`, and for each connection the driver opens, dials the target and runs our own
//! rustls handshake (SNI and verification for `tls_host`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use mongodb::options::{ClientOptions, Credential, ServerAddress, Tls, TlsOptions};
use rustls::ClientConfig;
use sag_core::{ConnectionConfig, NetTarget, SslMode, opt};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

use crate::tls;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SELECTION_TIMEOUT: Duration = Duration::from_secs(15);

/// A local TLS forwarder; stops when dropped.
pub struct Forwarder {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Forwarder {
    pub async fn start(host: String, port: u16, tls_host: String, config: Arc<ClientConfig>) -> anyhow::Result<Self> {
        // Check once up front so a certificate problem is reported as such, not as a selection timeout.
        let tcp = tls::dial(&host, port, CONNECT_TIMEOUT).await?;
        tls::handshake(tcp, config.clone(), &tls_host, CONNECT_TIMEOUT).await?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.context("cannot open a local TLS forwarder")?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let mut conns = JoinSet::new();
            loop {
                tokio::select! {
                    acc = listener.accept() => {
                        let Ok((mut inbound, _)) = acc else { continue };
                        let (host, tls_host, config) = (host.clone(), tls_host.clone(), config.clone());
                        conns.spawn(async move {
                            let _ = inbound.set_nodelay(true);
                            let Ok(tcp) = tls::dial(&host, port, CONNECT_TIMEOUT).await else { return };
                            let Ok(mut out) = tls::handshake(tcp, config, &tls_host, CONNECT_TIMEOUT).await else { return };
                            let _ = tokio::io::copy_bidirectional_with_sizes(&mut inbound, &mut out, 64 << 10, 64 << 10).await;
                        });
                    }
                    Some(_) = conns.join_next(), if !conns.is_empty() => {}
                }
            }
        });
        Ok(Forwarder { addr, task })
    }
}

/// What [`options`] produced.
pub struct Plan {
    pub options: ClientOptions,
    pub forwarder: Option<Forwarder>,
    /// A combined certificate + key file written for the driver; delete once the client exists.
    pub temp_pem: Option<PathBuf>,
}

impl Drop for Plan {
    fn drop(&mut self) {
        if let Some(p) = self.temp_pem.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// `user@host:port/db` style hosts of a connection string, for labels.
pub fn url_hosts(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let rest = rest.split(['/', '?']).next().unwrap_or(rest);
    rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest).to_string()
}

fn url_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        k.eq_ignore_ascii_case(key).then(|| v.to_string())
    })
}

fn truthy(v: Option<String>) -> Option<bool> {
    v.map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

/// Rewrites a connection string to reach a single tunneled `host:port` directly: `mongodb+srv` becomes
/// `mongodb` (keeping SRV's implied TLS and `authSource=admin`), the host list is replaced, and
/// `directConnection=true` is set. TLS is turned off in the URL when the forwarder handles it.
pub fn tunnel_url(url: &str, host: &str, port: u16, tls_by_forwarder: bool) -> anyhow::Result<String> {
    let (scheme, rest) =
        url.split_once("://").ok_or_else(|| anyhow!("Invalid MongoDB connection string: missing mongodb://"))?;
    let srv = scheme.eq_ignore_ascii_case("mongodb+srv");
    if !srv && !scheme.eq_ignore_ascii_case("mongodb") {
        bail!("Invalid MongoDB connection string: unknown scheme {scheme}://");
    }
    let (authority, tail) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let creds = authority.rsplit_once('@').map(|(c, _)| c);
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, q),
        None => (tail, ""),
    };
    let mut params: Vec<(String, String)> = query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            k != "directconnection"
                && k != "replicaset"
                && k != "loadbalanced"
                && k != "srvmaxhosts"
                && k != "srvservicename"
        })
        .collect();
    let has = |params: &Vec<(String, String)>, key: &str| params.iter().any(|(k, _)| k.eq_ignore_ascii_case(key));
    if srv && !has(&params, "authSource") {
        params.push(("authSource".into(), "admin".into()));
    }
    if tls_by_forwarder {
        params.retain(|(k, _)| !k.eq_ignore_ascii_case("tls") && !k.eq_ignore_ascii_case("ssl"));
        params.push(("tls".into(), "false".into()));
    } else if srv && !has(&params, "tls") && !has(&params, "ssl") {
        params.push(("tls".into(), "true".into()));
    }
    params.push(("directConnection".into(), "true".into()));
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    let mut out = "mongodb://".to_string();
    if let Some(c) = creds {
        out.push_str(c);
        out.push('@');
    }
    out.push_str(&format!("{host}:{port}"));
    out.push_str(if path.is_empty() { "/" } else { path });
    out.push('?');
    out.push_str(&params.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"));
    Ok(out)
}

/// Whether a connection string asks for TLS (explicitly, or by being `mongodb+srv`).
fn url_wants_tls(url: &str) -> bool {
    truthy(url_param(url, "tls").or_else(|| url_param(url, "ssl")))
        .unwrap_or_else(|| url.trim_start().to_ascii_lowercase().starts_with("mongodb+srv://"))
}

/// The driver's TLS options for `config.tls` (driver-native verification).
fn native_tls(config: &ConnectionConfig) -> anyhow::Result<(TlsOptions, Option<PathBuf>)> {
    let t = &config.tls;
    let mut o = TlsOptions::default();
    if t.mode == SslMode::Require && t.ca_cert.trim().is_empty() || t.mode == SslMode::Prefer {
        o.allow_invalid_certificates = Some(true);
    }
    if !t.ca_cert.trim().is_empty() {
        o.ca_file_path = Some(PathBuf::from(t.ca_cert.trim()));
    }
    let mut temp = None;
    if !t.client_cert.trim().is_empty() {
        // Validates the files (and refuses encrypted keys with a clear message).
        tls::client_config(t, &config.secrets)?;
        if t.client_key.trim().is_empty() || t.client_key.trim() == t.client_cert.trim() {
            o.cert_key_file_path = Some(PathBuf::from(t.client_cert.trim()));
        } else {
            // The driver wants certificate and key in one file.
            let mut pem =
                std::fs::read(t.client_cert.trim()).with_context(|| format!("cannot read {}", t.client_cert))?;
            pem.push(b'\n');
            pem.extend(std::fs::read(t.client_key.trim()).with_context(|| format!("cannot read {}", t.client_key))?);
            let path = std::env::temp_dir().join(format!("sag-mongo-{}.pem", uuid::Uuid::new_v4()));
            write_private(&path, &pem)?;
            o.cert_key_file_path = Some(path.clone());
            temp = Some(path);
        }
    }
    Ok((o, temp))
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).with_context(|| format!("cannot write {}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}

/// Builds client options for `config`, reaching the server at `target`.
pub async fn options(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Plan> {
    let mode = config.tls.mode;
    let tunneled = target.is_tunneled();
    let url = config.url.trim();
    let mut plan = Plan { options: ClientOptions::builder().build(), forwarder: None, temp_pem: None };

    if !url.is_empty() {
        let url_tls = url_wants_tls(url);
        // config.tls strengthens what the URL says; `Disable`/`Prefer` leave the URL in charge.
        let tls_on = url_tls || matches!(mode, SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull);
        if tunneled {
            let fwd = if tls_on {
                let cfg = tls::client_config(&effective_tls(config, url_tls), &config.secrets)?;
                Some(Forwarder::start(target.host.clone(), target.port, target.tls_host.clone(), cfg).await?)
            } else {
                None
            };
            let (h, p) = match &fwd {
                Some(f) => (f.addr.ip().to_string(), f.addr.port()),
                None => (target.host.clone(), target.port),
            };
            let rewritten = tunnel_url(url, &h, p, fwd.is_some())?;
            plan.options =
                ClientOptions::parse(&rewritten).await.map_err(|e| anyhow!("Invalid connection string: {e}"))?;
            plan.forwarder = fwd;
        } else {
            plan.options = ClientOptions::parse(url).await.map_err(|e| anyhow!("Invalid connection string: {e}"))?;
            match mode {
                SslMode::VerifyCa if single_host(&plan.options) => {
                    let (host, port) = first_host(&plan.options);
                    let cfg = tls::client_config(&config.tls, &config.secrets)?;
                    let fwd = Forwarder::start(host.clone(), port, host, cfg).await?;
                    redirect(&mut plan.options, &fwd);
                    plan.forwarder = Some(fwd);
                }
                SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
                    let (o, temp) = native_tls(config)?;
                    plan.options.tls = Some(Tls::Enabled(o));
                    plan.temp_pem = temp;
                }
                SslMode::Disable | SslMode::Prefer => {
                    if url_tls && (!config.tls.ca_cert.trim().is_empty() || !config.tls.client_cert.trim().is_empty()) {
                        let mut t = config.tls.clone();
                        t.mode = SslMode::VerifyFull;
                        let mut c = config.clone();
                        c.tls = t;
                        let (o, temp) = native_tls(&c)?;
                        plan.options.tls = Some(Tls::Enabled(o));
                        plan.temp_pem = temp;
                    }
                }
            }
        }
        // Fields fill what the URL leaves out.
        if plan.options.credential.as_ref().is_none_or(|c| c.username.is_none()) && !config.user.is_empty() {
            plan.options.credential = Some(credential(config));
        } else if let Some(c) = plan.options.credential.as_mut()
            && c.password.is_none()
            && c.username.is_some()
        {
            c.password = config.secrets.password.clone();
        }
        if !config.database.trim().is_empty() {
            plan.options.default_database = Some(config.database.trim().to_string());
        }
    } else {
        let srv = config.option_bool(opt::SRV);
        let host = config.host_or_localhost().trim().to_string();
        if srv && !tunneled {
            if host.contains(['/', '?', '@', ':', ',']) {
                bail!("With SRV, the host must be a bare DNS name such as cluster0.example.mongodb.net");
            }
            plan.options = ClientOptions::parse(format!("mongodb+srv://{host}/"))
                .await
                .map_err(|e| anyhow!("SRV lookup for {host} failed: {e}"))?;
        } else {
            plan.options.hosts = if !tunneled && host.contains(',') {
                host.split(',').map(|h| parse_host(h.trim(), target.port)).collect::<anyhow::Result<_>>()?
            } else {
                vec![ServerAddress::Tcp { host: target.host.clone(), port: Some(target.port) }]
            };
        }
        let replica_set = config.option(opt::REPLICA_SET).trim().to_string();
        if !replica_set.is_empty() && !tunneled {
            plan.options.repl_set_name = Some(replica_set);
        } else if plan.options.hosts.len() == 1 && !srv || tunneled {
            plan.options.direct_connection = Some(true);
        }
        if !config.user.is_empty() {
            plan.options.credential = Some(credential(config));
        }
        if !config.database.trim().is_empty() {
            plan.options.default_database = Some(config.database.trim().to_string());
        }
        // TLS
        let mut use_tls = match mode {
            SslMode::Disable => false,
            SslMode::Prefer => {
                if srv {
                    true
                } else if plan.options.hosts.len() == 1 {
                    tls::probe(&target.host, target.port, &target.tls_host, Duration::from_secs(5)).await
                } else {
                    false
                }
            }
            _ => true,
        };
        if srv && mode == SslMode::Disable && !tunneled {
            // SRV implies TLS unless asked otherwise; respect an explicit Disable.
            use_tls = false;
        }
        if use_tls {
            let forward = tunneled || (mode == SslMode::VerifyCa && single_host(&plan.options));
            if forward {
                let (host, port) = first_host(&plan.options);
                let tls_host = if tunneled { target.tls_host.clone() } else { host.clone() };
                let mut t = config.tls.clone();
                if t.mode == SslMode::Prefer {
                    t.mode = SslMode::Require;
                }
                let cfg = tls::client_config(&t, &config.secrets)?;
                let fwd = Forwarder::start(host, port, tls_host, cfg).await?;
                redirect(&mut plan.options, &fwd);
                plan.options.tls = Some(Tls::Disabled);
                plan.forwarder = Some(fwd);
            } else {
                let (o, temp) = native_tls(config)?;
                plan.options.tls = Some(Tls::Enabled(o));
                plan.temp_pem = temp;
            }
        } else {
            plan.options.tls = Some(Tls::Disabled);
        }
    }
    plan.options.app_name = Some("Sagittarion".into());
    plan.options.connect_timeout = Some(CONNECT_TIMEOUT);
    plan.options.server_selection_timeout = Some(SELECTION_TIMEOUT);
    if let Some(c) = plan.options.credential.as_mut()
        && c.source.is_none()
    {
        let src = config.option(opt::AUTH_SOURCE).trim();
        if !src.is_empty() {
            c.source = Some(src.to_string());
        }
    }
    Ok(plan)
}

/// The TLS settings the forwarder uses for a tunneled connection string.
fn effective_tls(config: &ConnectionConfig, url_tls: bool) -> sag_core::TlsConfig {
    let mut t = config.tls.clone();
    if matches!(t.mode, SslMode::Disable | SslMode::Prefer) && url_tls {
        // The URL asked for TLS: verify like the driver would, unless it allows invalid certificates.
        let insecure = truthy(
            url_param(&config.url, "tlsAllowInvalidCertificates").or_else(|| url_param(&config.url, "tlsInsecure")),
        )
        .unwrap_or(false);
        t.mode = if insecure { SslMode::Require } else { SslMode::VerifyFull };
        if let Some(ca) = url_param(&config.url, "tlsCAFile")
            && t.ca_cert.trim().is_empty()
        {
            t.ca_cert = ca;
        }
    }
    t
}

fn credential(config: &ConnectionConfig) -> Credential {
    let mut c = Credential::default();
    c.username = Some(config.user.clone());
    c.password = config.secrets.password.clone();
    let src = config.option(opt::AUTH_SOURCE).trim();
    c.source = Some(if src.is_empty() { "admin".to_string() } else { src.to_string() });
    c
}

fn parse_host(h: &str, default_port: u16) -> anyhow::Result<ServerAddress> {
    if let Some(rest) = h.strip_prefix('[') {
        let (host, port) = rest.split_once(']').ok_or_else(|| anyhow!("Invalid host {h}"))?;
        let port =
            port.strip_prefix(':').map(|p| p.parse::<u16>()).transpose().map_err(|_| anyhow!("Invalid port in {h}"))?;
        return Ok(ServerAddress::Tcp { host: host.to_string(), port: Some(port.unwrap_or(default_port)) });
    }
    match h.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Ok(ServerAddress::Tcp {
            host: host.to_string(),
            port: Some(port.parse().map_err(|_| anyhow!("Invalid port in {h}"))?),
        }),
        _ => Ok(ServerAddress::Tcp { host: h.to_string(), port: Some(default_port) }),
    }
}

fn single_host(o: &ClientOptions) -> bool {
    o.hosts.len() == 1 && o.repl_set_name.is_none() && matches!(o.hosts[0], ServerAddress::Tcp { .. })
}

fn first_host(o: &ClientOptions) -> (String, u16) {
    match o.hosts.first() {
        Some(ServerAddress::Tcp { host, port }) => (host.clone(), port.unwrap_or(27017)),
        _ => ("localhost".into(), 27017),
    }
}

/// Points the client at the forwarder, as a direct connection without TLS.
fn redirect(o: &mut ClientOptions, fwd: &Forwarder) {
    o.hosts = vec![ServerAddress::Tcp { host: fwd.addr.ip().to_string(), port: Some(fwd.addr.port()) }];
    o.direct_connection = Some(true);
    o.repl_set_name = None;
    o.tls = Some(Tls::Disabled);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_urls() {
        assert_eq!(
            tunnel_url(
                "mongodb+srv://bob:pw@cluster0.x.net/shop?retryWrites=true&w=majority",
                "127.0.0.1",
                40000,
                false
            )
            .unwrap(),
            "mongodb://bob:pw@127.0.0.1:40000/shop?retryWrites=true&w=majority&authSource=admin&tls=true&directConnection=true"
        );
        assert_eq!(
            tunnel_url("mongodb://a:1,b:2/?replicaSet=rs0&tls=true", "127.0.0.1", 5, true).unwrap(),
            "mongodb://127.0.0.1:5/?tls=false&directConnection=true"
        );
        assert_eq!(tunnel_url("mongodb://h", "::1", 5, false).unwrap(), "mongodb://[::1]:5/?directConnection=true");
        assert!(tunnel_url("http://x", "h", 1, false).is_err());
    }

    #[test]
    fn hosts_and_params() {
        assert_eq!(url_hosts("mongodb://bob:pw@h1:1,h2:2/db?x=1"), "h1:1,h2:2");
        assert_eq!(url_hosts("mongodb+srv://c.example.net"), "c.example.net");
        assert!(url_wants_tls("mongodb+srv://c.example.net"));
        assert!(!url_wants_tls("mongodb+srv://c.example.net/?tls=false"));
        assert!(url_wants_tls("mongodb://h/?ssl=true"));
        assert!(!url_wants_tls("mongodb://h/"));
        assert!(matches!(parse_host("h:27018", 1), Ok(ServerAddress::Tcp { port: Some(27018), .. })));
        assert!(matches!(parse_host("[::1]:5", 1), Ok(ServerAddress::Tcp { port: Some(5), .. })));
        assert!(matches!(parse_host("h", 7), Ok(ServerAddress::Tcp { port: Some(7), .. })));
    }
}
