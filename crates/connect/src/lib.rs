//! Opens a saved connection: sets up SSH (a tunnel, or the remote SQLite helper) when the connection uses it,
//! and hands the rest to the driver for its database kind.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use sag_core::kind::Endpoint;
use sag_core::*;
use sag_ssh::{HostKeyVerifier, SshOptions, SshSession, Tunnel};

pub use sag_ssh;

/// What connecting needs beyond the connection itself.
#[derive(Clone)]
pub struct Env {
    /// The app's store of trusted SSH host keys.
    pub known_hosts: PathBuf,
    /// Asks the user about unknown or changed host keys.
    pub verifier: Arc<dyn HostKeyVerifier>,
    /// Saved SSH profiles, for connections that use one (with their secrets filled in).
    pub ssh_profiles: Vec<SshProfile>,
}

/// An open connection.
pub struct Opened {
    pub driver: Arc<dyn Driver>,
    /// The SSH session, when the connection goes through one (for the remote file browser).
    pub ssh: Option<Arc<SshSession>>,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

/// Makes ring the process-wide rustls crypto provider. Several drivers' dependencies enable both ring and
/// aws-lc-rs, and rustls then has no implicit default, so libraries that call `ClientConfig::builder()`
/// would panic. Idempotent; [`connect`] calls it.
pub fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Connects. Errors carry context saying which step failed (SSH or the database).
pub async fn connect(config: &ConnectionConfig, env: &Env) -> anyhow::Result<Opened> {
    init_tls();
    match tokio::time::timeout(CONNECT_TIMEOUT, connect_inner(config, env)).await {
        Ok(r) => r,
        Err(_) => bail!("Timed out connecting to {}", config.target()),
    }
}

/// Connects, reads what the server reports about itself, and disconnects.
pub async fn test(config: &ConnectionConfig, env: &Env) -> anyhow::Result<ServerInfo> {
    let opened = connect(config, env).await?;
    let info = opened.driver.info();
    opened.driver.close().await;
    Ok(info)
}

/// The SSH options for a connection: its own settings, or those of the profile it names.
pub fn ssh_options(config: &ConnectionConfig, env: &Env) -> anyhow::Result<SshOptions> {
    let (ssh, password, passphrase) = match config.ssh_profile_id.as_deref().filter(|s| !s.is_empty()) {
        Some(id) => {
            let p = env
                .ssh_profiles
                .iter()
                .find(|p| p.id == id)
                .with_context(|| "The SSH profile this connection uses no longer exists")?;
            (p.ssh.clone(), p.password.clone(), p.passphrase.clone())
        }
        None => (config.ssh.clone(), config.secrets.ssh_password.clone(), config.secrets.ssh_passphrase.clone()),
    };
    if ssh.host.trim().is_empty() {
        bail!("Enter the SSH host");
    }
    Ok(SshOptions {
        config: ssh,
        password,
        passphrase,
        known_hosts: env.known_hosts.clone(),
        verifier: env.verifier.clone(),
    })
}

async fn open_ssh(config: &ConnectionConfig, env: &Env) -> anyhow::Result<Arc<SshSession>> {
    let opts = ssh_options(config, env)?;
    let target = opts.config.target();
    SshSession::connect(opts).await.with_context(|| format!("SSH to {target}"))
}

async fn connect_inner(config: &ConnectionConfig, env: &Env) -> anyhow::Result<Opened> {
    let kind = config.kind;
    // Remote SQLite: the file lives on the SSH host.
    if kind == DbKind::Sqlite && config.tunnel {
        let session = open_ssh(config, env).await?;
        let driver = sag_sqlite_remote::connect(config, session.clone()).await.inspect_err(|_| {
            let s = session.clone();
            tokio::spawn(async move { s.close().await });
        })?;
        return Ok(Opened {
            driver: Arc::new(Tunneled { inner: driver, tunnel: None, session: Some(session.clone()) }),
            ssh: Some(session),
        });
    }

    if kind.endpoint() == Endpoint::Network && config.tunnel && kind.supports_tunnel() {
        if kind == DbKind::MongoDb && config.option_bool(opt::SRV) {
            bail!("MongoDB SRV connections cannot go through an SSH tunnel; enter the host directly");
        }
        // The options are kept so that the tunnel can make a new SSH connection when this one drops; the
        // driver's own reconnect (to the tunnel's local port) then goes through without the user noticing.
        let opts = ssh_options(config, env)?;
        let target = opts.config.target();
        let session = SshSession::connect(opts.clone()).await.with_context(|| format!("SSH to {target}"))?;
        let remote_host = config.host_or_localhost().to_string();
        let port = if config.port == 0 { kind.default_port() } else { config.port };
        let tunnel = match session.forward_reconnecting(&remote_host, port, opts).await {
            Ok(t) => t,
            Err(e) => {
                session.close().await;
                return Err(e.context(format!("Forwarding to {remote_host}:{port} through SSH")));
            }
        };
        let target = NetTarget::tunneled(config, tunnel.local_port());
        let driver = match network(config, &target).await {
            Ok(d) => d,
            Err(e) => {
                tunnel.close();
                session.close().await;
                return Err(e);
            }
        };
        return Ok(Opened {
            // The tunnel knows the SSH session it uses now, which changes when it reconnects.
            driver: Arc::new(Tunneled { inner: driver, tunnel: Some(tunnel), session: None }),
            ssh: Some(session),
        });
    }

    let driver = match kind.endpoint() {
        Endpoint::Network => network(config, &NetTarget::direct(config)).await?,
        _ => local(config).await?,
    };
    Ok(Opened { driver, ssh: None })
}

async fn network(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    match config.kind {
        // CockroachDB speaks PostgreSQL's protocol; the driver follows where its catalog differs.
        DbKind::Postgres | DbKind::CockroachDb => sag_postgres::connect(config, target).await,
        DbKind::MySql | DbKind::MariaDb => sag_mysql::connect(config, target).await,
        DbKind::ClickHouse => sag_clickhouse::connect(config, target).await,
        DbKind::MongoDb => sag_mongodb::connect(config, target).await,
        DbKind::Redis => sag_redis::connect(config, target).await,
        DbKind::SqlServer => sag_mssql::connect(config, target).await,
        other => bail!("{} is not a network database", other.label()),
    }
}

async fn local(config: &ConnectionConfig) -> anyhow::Result<Arc<dyn Driver>> {
    match config.kind {
        DbKind::Sqlite => sag_sqlite::open(config).await,
        DbKind::DuckDb => sag_duckdb::connect(config).await,
        DbKind::Turso => sag_turso::connect(config).await,
        DbKind::Snowflake => sag_snowflake::connect(config).await,
        DbKind::Odbc => sag_odbc::connect(config).await,
        other => {
            network(config, &NetTarget::direct(config)).await.with_context(|| format!("Opening {}", other.label()))
        }
    }
}

/// A driver that keeps its SSH tunnel (and session) open for as long as it lives, and closes them with it.
struct Tunneled {
    inner: Arc<dyn Driver>,
    tunnel: Option<Tunnel>,
    /// The session when there is no tunnel (remote SQLite); a tunnel has its own.
    session: Option<Arc<SshSession>>,
}

impl Tunneled {
    fn ssh(&self) -> Option<Arc<SshSession>> {
        self.tunnel.as_ref().map(Tunnel::session).or_else(|| self.session.clone())
    }
}

#[async_trait]
impl Driver for Tunneled {
    fn kind(&self) -> DbKind {
        self.inner.kind()
    }

    fn info(&self) -> ServerInfo {
        let mut info = self.inner.info();
        if let Some(s) = self.ssh() {
            info.details.push(("SSH".into(), s.target()));
        }
        info
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        self.inner.catalog().await
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        self.inner.list_objects(req).await
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        self.inner.table_details(table).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        self.inner.definition(obj).await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let r = self.inner.execute(sql, ctx).await;
        if r.is_err()
            && let Some(err) = self.tunnel.as_ref().and_then(|t| t.last_error())
        {
            return r.with_context(|| format!("SSH tunnel: {err}"));
        }
        r
    }

    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        self.inner.browse(req, ctx).await
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        self.inner.count(table, filter).await
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        self.inner.apply(changes).await
    }

    fn in_transaction(&self) -> bool {
        self.inner.in_transaction()
    }

    fn cancel(&self) {
        self.inner.cancel()
    }

    async fn close(&self) {
        self.inner.close().await;
        if let Some(t) = &self.tunnel {
            t.close();
        }
        if let Some(s) = self.ssh() {
            s.close().await;
        }
    }
}
