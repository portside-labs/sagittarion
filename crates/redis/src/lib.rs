//! sag-redis: Redis (and Valkey) for Sagittarion.
//!
//! * The query editor runs one `redis-cli` style command line per statement on the **user connection**,
//!   which `SELECT` moves between databases. Replies become rows (see [`reply`]).
//! * Metadata and key browsing use separate connections, one per database index, so a `SCAN` of `db3` for
//!   the sidebar never changes the database the user selected, and a long browse never blocks the editor.
//! * Schemas are databases (`db0`, `db1`...); objects are keys. Browsing a key streams its contents in
//!   chunks (HSCAN, LRANGE, SSCAN, ZRANGE, XRANGE...).
//! * TLS is rustls over our own sockets, so certificates are checked against `NetTarget::tls_host` even
//!   through an SSH tunnel.

mod args;
mod browse;
mod commands;
mod meta;
mod reply;
mod tls;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use parking_lot::Mutex;
use redis::aio::MultiplexedConnection;
use redis::{AsyncConnectionConfig, ProtocolVersion, RedisConnectionInfo, Value as RV};
use sag_core::{
    BrowseInfo, BrowseRequest, Capabilities, Catalog, ConnectionConfig, DbError, DbKind, Dialect, Driver, ExecContext,
    ListRequest, NetTarget, ObjectKind, ObjectSummary, ServerInfo, SslMode, TableDetails, TableRef,
};

pub use args::split_args;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Metadata and browse requests; the user connection has no timeout (BLPOP 0 is legitimate).
const META_TIMEOUT: Duration = Duration::from_secs(60);

/// Opens a Redis connection. `target` is where to dial (a tunnel's local end, or the configured host).
pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    Ok(RedisDriver::connect(config, target).await?)
}

/// Everything needed to open another connection to the same server.
struct Dialer {
    host: String,
    port: u16,
    tls_host: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    user: Option<String>,
    password: Option<String>,
    protocol: ProtocolVersion,
}

/// One multiplexed connection and the task driving its socket (aborted when dropped).
struct Conn {
    conn: MultiplexedConnection,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Dialer {
    async fn open(&self, db: i64, response_timeout: Option<Duration>) -> anyhow::Result<Conn> {
        let mut info = RedisConnectionInfo::default()
            .set_db(db)
            .set_protocol(self.protocol)
            .set_lib_name("sagittarion", env!("CARGO_PKG_VERSION"));
        if let Some(u) = self.user.as_deref().filter(|u| !u.is_empty()) {
            info = info.set_username(u);
        }
        if let Some(p) = self.password.as_deref().filter(|p| !p.is_empty()) {
            info = info.set_password(p);
        }
        let cfg = AsyncConnectionConfig::new()
            .set_response_timeout(response_timeout)
            .set_connection_timeout(Some(CONNECT_TIMEOUT));
        let tcp = tls::dial(&self.host, self.port, CONNECT_TIMEOUT).await?;
        let setup = async {
            match &self.tls {
                Some(tls_cfg) => {
                    let stream = tls::handshake(tcp, tls_cfg.clone(), &self.tls_host, CONNECT_TIMEOUT).await?;
                    let (conn, drive) = MultiplexedConnection::new_with_config(&info, stream, cfg).await?;
                    Ok::<_, anyhow::Error>((conn, tokio::spawn(drive)))
                }
                None => {
                    let (conn, drive) = MultiplexedConnection::new_with_config(&info, tcp, cfg).await?;
                    Ok((conn, tokio::spawn(drive)))
                }
            }
        };
        let (conn, task) = tokio::time::timeout(CONNECT_TIMEOUT, setup)
            .await
            .map_err(|_| anyhow!("timed out setting up the connection to {}:{}", self.host, self.port))??;
        Ok(Conn { conn, task })
    }
}

pub struct RedisDriver {
    dialer: Dialer,
    read_only: bool,
    configured_db: i64,
    current_db: AtomicI64,
    user: Mutex<Option<Arc<Conn>>>,
    meta: Mutex<HashMap<i64, Arc<Conn>>>,
    /// Command name of the user statement in flight, for `cancel`.
    running: Mutex<Option<String>>,
    /// `COMMAND INFO` answers: whether a command writes.
    write_flags: Mutex<HashMap<String, bool>>,
    version: String,
    label: String,
    details: Vec<(String, String)>,
    cluster: bool,
}

/// `0`, `3`, `db3` → database index.
pub fn parse_db(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0);
    }
    let t = t.strip_prefix("db").or_else(|| t.strip_prefix("DB")).unwrap_or(t);
    t.parse::<i64>().ok().filter(|n| *n >= 0)
}

pub fn schema_name(db: i64) -> String {
    format!("db{db}")
}

/// Converts a client error into a [`DbError`] with the server's code.
pub(crate) fn redis_err(e: redis::RedisError) -> anyhow::Error {
    if let Some(code) = e.code() {
        let detail = e.detail().map(str::to_string);
        return reply::server_error(code, detail.as_deref()).into();
    }
    anyhow!("{e}")
}

fn is_conn_error(e: &redis::RedisError) -> bool {
    e.is_io_error() || e.is_connection_dropped() || e.is_unrecoverable_error() || e.is_timeout()
}

impl RedisDriver {
    async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<RedisDriver>> {
        let db = parse_db(&config.database)
            .ok_or_else(|| anyhow!("Invalid Redis database {:?}: expected a number such as 0", config.database))?;
        let tls_cfg = match config.tls.mode {
            SslMode::Disable => None,
            SslMode::Prefer => {
                if tls::probe(&target.host, target.port, &target.tls_host, Duration::from_secs(5)).await {
                    Some(tls::client_config(&config.tls, &config.secrets)?)
                } else {
                    None
                }
            }
            _ => Some(tls::client_config(&config.tls, &config.secrets)?),
        };
        let user = Some(config.user.clone()).filter(|u| !u.trim().is_empty());
        let mut dialer = Dialer {
            host: target.host.clone(),
            port: target.port,
            tls_host: target.tls_host.clone(),
            tls: tls_cfg,
            user,
            password: config.secrets.password.clone(),
            protocol: ProtocolVersion::RESP3,
        };
        // RESP3 when the server speaks it (typed doubles, maps); RESP2 otherwise.
        let user_conn = match dialer.open(db, None).await {
            Ok(c) => c,
            Err(e) if resp3_unsupported(&e) => {
                dialer.protocol = ProtocolVersion::RESP2;
                dialer.open(db, None).await.map_err(|e| connect_error(e, config, target))?
            }
            Err(e) => return Err(connect_error(e, config, target)),
        };
        let mut c = user_conn.conn.clone();
        let info: RV = redis::cmd("INFO").arg("server").query_async(&mut c).await.unwrap_or(RV::Nil);
        let info = reply::scalar_text(&info).map(|s| s.into_owned()).unwrap_or_default();
        let field = |k: &str| {
            info.lines().find_map(|l| l.trim_end_matches('\r').strip_prefix(k).and_then(|r| r.strip_prefix(':')))
        };
        let product = if field("server_name") == Some("valkey") { "Valkey" } else { "Redis" };
        let ver = field("valkey_version").or_else(|| field("redis_version")).unwrap_or("?").to_string();
        let mode = field("redis_mode").unwrap_or("standalone").to_string();
        let databases: Option<String> =
            redis::cmd("CONFIG").arg("GET").arg("databases").query_async::<RV>(&mut c).await.ok().and_then(
                |v| match v {
                    RV::Array(a) if a.len() == 2 => reply::scalar_text(&a[1]).map(|s| s.into_owned()),
                    RV::Map(m) => m.first().and_then(|(_, v)| reply::scalar_text(v).map(|s| s.into_owned())),
                    _ => None,
                },
            );
        let role: Option<String> = redis::cmd("ROLE").query_async::<RV>(&mut c).await.ok().and_then(|v| match v {
            RV::Array(a) => a.first().and_then(|r| reply::scalar_text(r).map(|s| s.into_owned())),
            _ => None,
        });
        let mut details = vec![
            ("Server".to_string(), format!("{product} {ver}")),
            ("Mode".to_string(), mode.clone()),
            (
                "Protocol".to_string(),
                if dialer.protocol == ProtocolVersion::RESP3 { "RESP3" } else { "RESP2" }.to_string(),
            ),
            ("TLS".to_string(), if dialer.tls.is_some() { "on" } else { "off" }.to_string()),
        ];
        if let Some(r) = role {
            details.push(("Role".to_string(), r));
        }
        if let Some(d) = databases {
            details.push(("Databases".to_string(), d));
        }
        let host = config.host_or_localhost();
        let port = if config.port == 0 { 6379 } else { config.port };
        let mut label = if port == 6379 { host.to_string() } else { format!("{host}:{port}") };
        if config.tunnel {
            label.push_str(&format!(" via {}", config.ssh.target()));
        }
        Ok(Arc::new(RedisDriver {
            dialer,
            read_only: config.read_only,
            configured_db: db,
            current_db: AtomicI64::new(db),
            user: Mutex::new(Some(Arc::new(user_conn))),
            meta: Mutex::new(HashMap::new()),
            running: Mutex::new(None),
            write_flags: Mutex::new(HashMap::new()),
            version: format!("{product} {ver}"),
            label,
            details,
            cluster: mode == "cluster",
        }))
    }

    pub fn current_db(&self) -> i64 {
        self.current_db.load(Ordering::Acquire)
    }

    /// The user connection, reconnecting (to the selected database) when it was dropped.
    async fn user_conn(&self) -> anyhow::Result<MultiplexedConnection> {
        if let Some(c) = self.user.lock().as_ref() {
            return Ok(c.conn.clone());
        }
        let c = Arc::new(self.dialer.open(self.current_db(), None).await?);
        let mut slot = self.user.lock();
        let c = slot.get_or_insert(c);
        Ok(c.conn.clone())
    }

    fn reset_user(&self) {
        self.user.lock().take();
    }

    /// The metadata connection for database `db`.
    pub(crate) async fn meta(&self, db: i64) -> anyhow::Result<MultiplexedConnection> {
        if let Some(c) = self.meta.lock().get(&db) {
            return Ok(c.conn.clone());
        }
        let c = Arc::new(self.dialer.open(db, Some(META_TIMEOUT)).await?);
        let mut map = self.meta.lock();
        let c = map.entry(db).or_insert(c);
        Ok(c.conn.clone())
    }

    /// Runs a metadata command on database `db`, reconnecting once if the connection was lost.
    pub(crate) async fn meta_query(&self, db: i64, cmd: &redis::Cmd) -> anyhow::Result<RV> {
        let mut conn = self.meta(db).await?;
        match cmd.query_async::<RV>(&mut conn).await {
            Ok(v) => Ok(v),
            Err(e) if is_conn_error(&e) => {
                self.meta.lock().remove(&db);
                let mut conn = self.meta(db).await?;
                cmd.query_async::<RV>(&mut conn).await.map_err(redis_err)
            }
            Err(e) => Err(redis_err(e)),
        }
    }

    /// Whether `name` writes, asking the server about commands the driver does not know.
    async fn is_write(&self, name: &str, args: &[String]) -> anyhow::Result<bool> {
        if let Some(w) = commands::writes(name, args) {
            return Ok(w);
        }
        if let Some(w) = self.write_flags.lock().get(name) {
            return Ok(*w);
        }
        let info =
            self.meta_query(self.configured_db, redis::cmd("COMMAND").arg("INFO").arg(name)).await.map_err(|e| {
                anyhow!("Cannot tell whether {name} writes ({e:#}); it is refused on a read-only connection")
            })?;
        let w = command_info_writes(&info);
        self.write_flags.lock().insert(name.to_string(), w);
        Ok(w)
    }
}

fn resp3_unsupported(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}").to_ascii_lowercase();
    m.contains("noproto") || (m.contains("unknown command") && m.contains("hello")) || m.contains("protocol error")
}

fn connect_error(e: anyhow::Error, config: &ConnectionConfig, target: &NetTarget) -> anyhow::Error {
    let m = format!("{e:#}");
    if m.contains("WRONGPASS") || m.contains("NOAUTH") || m.to_ascii_lowercase().contains("authentication") {
        return e.context(format!("Authentication failed for {}", config.target()));
    }
    e.context(format!("Cannot connect to Redis at {}:{}", target.host, target.port))
}

/// `COMMAND INFO name` → whether its flags include `write`.
fn command_info_writes(v: &RV) -> bool {
    fn flags_have_write(v: &RV) -> bool {
        match v {
            RV::Array(a) | RV::Set(a) => a.iter().any(|f| reply::scalar_text(f).is_some_and(|s| s == "write")),
            _ => false,
        }
    }
    match v {
        RV::Array(cmds) => cmds.iter().any(|c| match c {
            RV::Array(fields) => fields.get(2).is_some_and(flags_have_write),
            _ => false,
        }),
        _ => false,
    }
}

#[async_trait]
impl Driver for RedisDriver {
    fn kind(&self) -> DbKind {
        DbKind::Redis
    }

    fn info(&self) -> ServerInfo {
        let db = self.current_db();
        ServerInfo {
            version: self.version.clone(),
            label: format!("{}/{}", self.label, db),
            details: self.details.clone(),
            read_only: self.read_only,
            database: Some(schema_name(db)),
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Redis,
            object_kinds: vec![ObjectKind::Key],
            edit: false,
            transactions: false,
            explain: None,
            sql_filter: false,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        meta::catalog(self).await
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        meta::list_objects(self, req).await
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        meta::table_details(self, table).await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let started = Instant::now();
        let args = args::split_args(sql)?;
        if args.is_empty() {
            ctx.done(None, None, started.elapsed());
            return Ok(());
        }
        let name = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
        let upper: Vec<String> = args[1..].iter().map(|a| String::from_utf8_lossy(a).to_ascii_uppercase()).collect();
        if let Some(why) = commands::refused(&name, &upper) {
            return Err(DbError::new(why).into());
        }
        if (self.read_only || ctx.read_only) && self.is_write(&name, &upper).await? {
            return Err(DbError::new(format!(
                "{name} can modify data and this connection is read-only{}",
                match name.as_str() {
                    "EVAL" | "EVALSHA" => " (use EVAL_RO / EVALSHA_RO)",
                    "FCALL" => " (use FCALL_RO)",
                    _ => "",
                }
            ))
            .into());
        }
        let mut cmd = redis::cmd(&name);
        for a in &args[1..] {
            cmd.arg(a.as_slice());
        }
        let mut conn = self.user_conn().await?;
        *self.running.lock() = Some(name.clone());
        let res = tokio::select! {
            r = cmd.query_async::<RV>(&mut conn) => r,
            _ = ctx.cancel_token().cancelled() => {
                self.running.lock().take();
                self.reset_user();
                return Err(anyhow!("Cancelled"));
            }
        };
        self.running.lock().take();
        let reply = match res {
            Ok(v) => v,
            Err(e) => {
                if is_conn_error(&e) {
                    self.reset_user();
                    // A dropped idle connection: retry reads once on a fresh one.
                    if commands::writes(&name, &upper) == Some(false) && !matches!(name.as_str(), "EXEC" | "DISCARD") {
                        let mut conn = self.user_conn().await?;
                        cmd.query_async::<RV>(&mut conn).await.map_err(redis_err)?
                    } else {
                        return Err(redis_err(e));
                    }
                } else {
                    return Err(redis_err(e));
                }
            }
        };
        match name.as_str() {
            "SELECT" => {
                if let Some(n) = upper.first().and_then(|s| s.parse::<i64>().ok()) {
                    self.current_db.store(n, Ordering::Release);
                }
            }
            "RESET" => self.current_db.store(0, Ordering::Release),
            _ => {}
        }
        if self.cluster && matches!(&reply, RV::ServerError(e) if e.code() == "MOVED") {
            ctx.notice("This server runs in cluster mode; keys in other slots live on other nodes");
        }
        reply::render(&name, &upper, reply, ctx, started)
    }

    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        browse::browse(self, req, ctx).await
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        browse::count(self, table, filter).await
    }

    fn cancel(&self) {
        let running = self.running.lock().take();
        if let Some(name) = running {
            let kill = if commands::is_script(&name) {
                Some("SCRIPT")
            } else if commands::is_function(&name) {
                Some("FUNCTION")
            } else {
                None
            };
            if let (Some(kill), Ok(handle)) = (kill, tokio::runtime::Handle::try_current()) {
                // A running script keeps the server busy even after its client goes away.
                if let Some(c) = self.meta.lock().get(&self.configured_db) {
                    let mut conn = c.conn.clone();
                    handle.spawn(async move {
                        let _ = redis::cmd(kill).arg("KILL").query_async::<RV>(&mut conn).await;
                    });
                }
            }
        }
        self.reset_user();
    }

    async fn close(&self) {
        self.user.lock().take();
        self.meta.lock().clear();
    }
}

/// Database index of a schema name (`db3`), or the user's current database when absent.
pub(crate) fn db_of(drv: &RedisDriver, schema: Option<&str>) -> anyhow::Result<i64> {
    match schema {
        None => Ok(drv.current_db()),
        Some(s) => parse_db(s).ok_or_else(|| anyhow!("{s:?} is not a Redis database (expected db0, db1...)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_databases() {
        assert_eq!(parse_db(""), Some(0));
        assert_eq!(parse_db("3"), Some(3));
        assert_eq!(parse_db("db12"), Some(12));
        assert_eq!(parse_db("x"), None);
        assert_eq!(parse_db("-1"), None);
    }

    #[test]
    fn command_info_flags() {
        let info = RV::Array(vec![RV::Array(vec![
            RV::BulkString(b"json.set".to_vec()),
            RV::Int(-4),
            RV::Set(vec![RV::SimpleString("write".into()), RV::SimpleString("denyoom".into())]),
        ])]);
        assert!(command_info_writes(&info));
        let info = RV::Array(vec![RV::Array(vec![
            RV::BulkString(b"json.get".to_vec()),
            RV::Int(-2),
            RV::Array(vec![RV::SimpleString("readonly".into())]),
        ])]);
        assert!(!command_info_writes(&info));
        assert!(!command_info_writes(&RV::Array(vec![RV::Nil])));
    }
}
