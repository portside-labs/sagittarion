//! Snowflake over the SQL REST API v2.
//!
//! * Authentication: a programmatic access token (`opt::AUTH = pat`), an OAuth token (`oauth`) or a key
//!   pair (`keypair`, a signed JWT renewed before it expires).
//! * Results stream into storage partition by partition: the first comes with the response, the rest are
//!   downloaded a few at a time and written in order as they arrive.
//! * The API keeps no session between requests, so `USE DATABASE/SCHEMA/WAREHOUSE/ROLE` is run to check it
//!   and then remembered by the driver and sent with every later statement. Explicit transactions do not
//!   span statements (`transactions: false`); staged edits are applied atomically by one scripting block.
//! * `config.url`, when set, replaces `https://<account>.snowflakecomputing.com` (private link, tests).
//! * `opt::EXTRA` takes `k=v;k=v`: `timeout=<seconds>` sets the statement timeout, anything else is sent
//!   as a session parameter (e.g. `TIMEZONE=UTC`).

mod api;
mod auth;
mod convert;
mod meta;
mod sql;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, bail};
use async_trait::async_trait;
use futures::StreamExt;
use parking_lot::Mutex;
use sag_core::{
    BrowseInfo, BrowseRequest, CancellationToken, Capabilities, Catalog, Change, ConnectionConfig, DbError, DbKind,
    Dialect, Driver, ExecContext, ListRequest, ObjectKind, ObjectRef, ObjectSummary, ServerInfo, TableDetails,
    TableRef, opt,
};

pub use api::{Session, Settings};
pub use auth::{account_identifier, base_url, jwt_account, load_private_key, public_key_fingerprint};

use crate::api::{Api, ResultSet, Submitted};
use crate::convert::{Conv, Sink};

/// Partitions downloaded ahead of the one being written.
const PREFETCH: usize = 4;

/// Connects and checks the credentials with a first statement.
pub async fn connect(config: &ConnectionConfig) -> anyhow::Result<Arc<dyn Driver>> {
    Ok(Arc::new(SnowflakeDriver::connect(config).await?))
}

pub struct SnowflakeDriver {
    api: Arc<Api>,
    session: Mutex<Session>,
    settings: Settings,
    read_only: bool,
    account: String,
    user: Mutex<String>,
    version: Mutex<String>,
    inflight: Mutex<HashMap<u64, CancellationToken>>,
    next_id: AtomicU64,
}

/// Removes a running statement from the cancel list when it ends.
struct Inflight<'a> {
    driver: &'a SnowflakeDriver,
    id: u64,
    token: CancellationToken,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        self.driver.inflight.lock().remove(&self.id);
    }
}

fn expand_home(path: &str) -> std::path::PathBuf {
    let p = path.trim();
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(h) = home {
            return std::path::Path::new(&h).join(rest);
        }
    }
    std::path::PathBuf::from(p)
}

impl SnowflakeDriver {
    pub async fn connect(config: &ConnectionConfig) -> anyhow::Result<Self> {
        let account = config.option(opt::ACCOUNT).trim().to_string();
        let base = auth::base_url(&account, &config.url)?;
        let token = || config.secrets.token.clone().filter(|t| !t.trim().is_empty());
        let auth = match config.option(opt::AUTH).trim().to_ascii_lowercase().as_str() {
            "" | "pat" | "token" => auth::Auth::Bearer {
                token: token().context("Enter the programmatic access token")?,
                kind: "PROGRAMMATIC_ACCESS_TOKEN",
            },
            "oauth" => auth::Auth::Bearer { token: token().context("Enter the OAuth access token")?, kind: "OAUTH" },
            "keypair" | "key_pair" | "key-pair" | "jwt" => {
                if account.is_empty() {
                    bail!("Key-pair authentication needs the account identifier");
                }
                if config.user.trim().is_empty() {
                    bail!("Key-pair authentication needs the user name");
                }
                let path = config.option(opt::PRIVATE_KEY_PATH);
                if path.trim().is_empty() {
                    bail!("Choose the private key file (PKCS#8 .p8) for key-pair authentication");
                }
                let path = expand_home(path);
                let bytes = tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("cannot read the private key {}", path.display()))?;
                let key = auth::load_private_key(&bytes, config.secrets.key_passphrase.as_deref())?;
                auth::Auth::KeyPair(Box::new(auth::KeyPairAuth::new(key, &account, &config.user)?))
            }
            other => bail!("Unknown Snowflake authentication `{other}` (use pat, keypair or oauth)"),
        };
        let mut settings = Settings::new();
        for (k, v) in sql::parse_extra(config.option(opt::EXTRA)) {
            if k.eq_ignore_ascii_case("timeout") {
                settings.timeout = Some(v.parse().with_context(|| format!("timeout must be seconds, not `{v}`"))?);
            } else {
                settings.parameters.insert(k.to_ascii_uppercase(), v);
            }
        }
        let session = Session {
            database: sql::resolve_name(&config.database),
            schema: sql::resolve_name(config.option(opt::SCHEMA)),
            warehouse: sql::resolve_name(config.option(opt::WAREHOUSE)),
            role: sql::resolve_name(config.option(opt::ROLE)),
        };
        let driver = SnowflakeDriver {
            api: Arc::new(Api::new(base, auth)?),
            session: Mutex::new(session),
            settings,
            read_only: config.read_only,
            account: auth::account_identifier(&account),
            user: Mutex::new(config.user.trim().to_string()),
            version: Mutex::new(String::new()),
            inflight: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        };
        driver.refresh().await?;
        Ok(driver)
    }

    pub fn session(&self) -> Session {
        self.session.lock().clone()
    }

    /// Reads back the session's version, user, role, database, schema and warehouse.
    async fn refresh(&self) -> anyhow::Result<()> {
        let t = self
            .query(
                "SELECT CURRENT_VERSION(), CURRENT_USER(), CURRENT_ROLE(), CURRENT_DATABASE(), CURRENT_SCHEMA(), \
                 CURRENT_WAREHOUSE()",
            )
            .await?;
        let Some(row) = t.rows.first() else { return Ok(()) };
        let get = |i: usize| row.get(i).cloned().flatten().filter(|s| !s.is_empty());
        if let Some(v) = get(0) {
            *self.version.lock() = v;
        }
        if let Some(u) = get(1) {
            *self.user.lock() = u;
        }
        let mut s = self.session.lock();
        if let Some(r) = get(2) {
            s.role = Some(r);
        }
        s.database = get(3).or(s.database.take());
        s.schema = get(4);
        if let Some(w) = get(5) {
            s.warehouse = Some(w);
        }
        Ok(())
    }

    fn register(&self, ctx: &ExecContext) -> Inflight<'_> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = ctx.cancel_token().child_token();
        self.inflight.lock().insert(id, token.clone());
        Inflight { driver: self, id, token }
    }

    /// Runs a statement for metadata or bookkeeping and collects every row as text.
    async fn query(&self, sql: &str) -> anyhow::Result<meta::Table> {
        let session = self.session();
        let never = CancellationToken::new();
        let Submitted::Done(bytes) = self.api.run(sql, &session, &self.settings, &never).await? else {
            bail!("cancelled")
        };
        let rs: ResultSet<'_> = serde_json::from_slice(&bytes).context("unexpected response from Snowflake")?;
        let md = rs.result_set_meta_data.unwrap_or_default();
        let columns: Vec<String> = md.row_type.iter().map(|r| r.name.clone()).collect();
        let mut rows = match rs.data {
            Some(d) => meta::rows_from(d.get())?,
            None => Vec::new(),
        };
        if md.partition_info.len() > 1 {
            let handle = rs.statement_handle.context("partitioned result without a statement handle")?;
            let api = &self.api;
            let mut parts =
                futures::stream::iter(1..md.partition_info.len()).map(|i| api.partition(&handle, i)).buffered(PREFETCH);
            while let Some(p) = parts.next().await {
                rows.extend(meta::partition_rows(&p?)?);
            }
        }
        Ok(meta::Table { columns, rows })
    }

    fn apply_use(&self, target: &sql::UseTarget) -> String {
        let mut s = self.session.lock();
        match target {
            sql::UseTarget::Database(d) => {
                s.database = Some(d.clone());
                s.schema = None;
                format!("Using database {d}")
            }
            sql::UseTarget::Schema { database, schema } => {
                if let Some(d) = database {
                    s.database = Some(d.clone());
                }
                s.schema = Some(schema.clone());
                format!("Using schema {}", schema)
            }
            sql::UseTarget::Warehouse(w) => {
                s.warehouse = Some(w.clone());
                format!("Using warehouse {w}")
            }
            sql::UseTarget::Role(r) => {
                s.role = Some(r.clone());
                format!("Using role {r}")
            }
        }
    }

    /// Writes a finished statement's result into `ctx`: rows, a row count, or a status message.
    async fn write_result(
        &self,
        sql: &str,
        bytes: &[u8],
        ctx: &ExecContext,
        cancel: &CancellationToken,
        t0: Instant,
    ) -> anyhow::Result<()> {
        let rs: ResultSet<'_> = serde_json::from_slice(bytes).context("unexpected response from Snowflake")?;
        let kw = sql::first_keyword(sql);
        let Some(md) = rs.result_set_meta_data else {
            ctx.done(None, rs.message.filter(|m| !m.is_empty()), t0.elapsed());
            return Ok(());
        };
        if sql::is_dml(&kw) {
            let from_stats = rs.stats.as_ref().and_then(|s| s.affected());
            let affected = from_stats.or_else(|| dml_counts(&md, rs.data));
            if let Some(n) = affected {
                ctx.done(Some(n), None, t0.elapsed());
                return Ok(());
            }
        }
        if sql::is_status_statement(&kw)
            && md.row_type.len() == 1
            && md.row_type[0].name.eq_ignore_ascii_case("status")
            && md.num_rows.unwrap_or(1) <= 1
        {
            let rows: Vec<Vec<Option<String>>> =
                rs.data.map(|d| serde_json::from_str(d.get())).transpose()?.unwrap_or_default();
            let msg = rows.into_iter().next().and_then(|r| r.into_iter().next()).flatten();
            ctx.done(None, msg, t0.elapsed());
            return Ok(());
        }

        let (metas, convs): (Vec<_>, Vec<Conv>) = md.row_type.iter().map(convert::column).unzip();
        let mut w = ctx.rows(metas);
        let mut sink = Sink::new(&mut w, &convs);
        if let Some(d) = rs.data {
            sink.write_rows(d.get()).context("unexpected result data from Snowflake")?;
        }
        let partitions = md.partition_info.len();
        let mut interrupted = false;
        if !sink.stopped && partitions > 1 {
            let handle = rs.statement_handle.clone().context("partitioned result without a statement handle")?;
            let api = &self.api;
            let mut parts = futures::stream::iter(1..partitions).map(|i| api.partition(&handle, i)).buffered(PREFETCH);
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { interrupted = true; break }
                    p = parts.next() => p,
                };
                match next {
                    None => break,
                    Some(p) => {
                        sink.write_partition(&p?).context("unexpected result data from Snowflake")?;
                        if sink.stopped {
                            break;
                        }
                    }
                }
            }
        }
        let stopped = sink.stopped || interrupted;
        drop(sink);
        let written = w.rows();
        let more = stopped && md.num_rows.is_none_or(|n| written < n);
        w.finish(more);
        Ok(())
    }

    fn normalize(&self, t: &TableRef) -> TableRef {
        meta::normalize(t, self.session.lock().database.is_none())
    }
}

/// `number of rows inserted` and friends, for DML results without `stats`.
fn dml_counts(md: &api::ResultSetMetaData, data: Option<&serde_json::value::RawValue>) -> Option<u64> {
    if md.row_type.is_empty() || !md.row_type.iter().all(|r| r.name.to_ascii_lowercase().starts_with("number of")) {
        return None;
    }
    let rows: Vec<Vec<Option<String>>> = serde_json::from_str(data?.get()).ok()?;
    let row = rows.first()?;
    Some(
        md.row_type
            .iter()
            .zip(row)
            .filter(|(r, _)| r.name.to_ascii_lowercase().starts_with("number of rows"))
            .filter_map(|(_, v)| v.as_deref()?.parse::<u64>().ok())
            .sum(),
    )
}

fn read_only_error() -> anyhow::Error {
    anyhow::Error::new(DbError::new(
        "This connection is read-only: only SELECT, SHOW, DESCRIBE, EXPLAIN, LIST and USE statements may run",
    ))
}

#[async_trait]
impl Driver for SnowflakeDriver {
    fn kind(&self) -> DbKind {
        DbKind::Snowflake
    }

    fn info(&self) -> ServerInfo {
        let s = self.session();
        let user = self.user.lock().clone();
        let version = self.version.lock().clone();
        let mut details = vec![("Account".to_string(), self.account.clone()), ("User".to_string(), user.clone())];
        for (k, v) in [("Role", &s.role), ("Warehouse", &s.warehouse), ("Database", &s.database), ("Schema", &s.schema)]
        {
            if let Some(v) = v {
                details.push((k.to_string(), v.clone()));
            }
        }
        details.push(("Authentication".to_string(), self.api.auth().label()));
        details.push(("Endpoint".to_string(), self.api.base().to_string()));
        ServerInfo {
            version: if version.is_empty() { "Snowflake".into() } else { format!("Snowflake {version}") },
            label: if user.is_empty() { self.account.clone() } else { format!("{user}@{}", self.account) },
            details,
            read_only: self.read_only,
            database: s.database,
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Snowflake,
            object_kinds: vec![
                ObjectKind::Table,
                ObjectKind::View,
                ObjectKind::MaterializedView,
                ObjectKind::Function,
                ObjectKind::Procedure,
                ObjectKind::Stage,
                ObjectKind::Sequence,
            ],
            edit: !self.read_only,
            transactions: false,
            explain: Some("EXPLAIN "),
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        self.catalog_impl().await
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        self.list_objects_impl(req).await
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        self.table_details_impl(table).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        self.definition_impl(obj).await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let t0 = Instant::now();
        if (self.read_only || ctx.read_only) && !sql::is_read_only_statement(sql) {
            return Err(read_only_error());
        }
        let guard = self.register(ctx);
        let use_target = sql::parse_use(sql);
        let session = self.session();
        let bytes = match self.api.run(sql, &session, &self.settings, &guard.token).await? {
            Submitted::Done(b) => b,
            Submitted::Cancelled => bail!("Cancelled"),
        };
        if let Some(target) = use_target {
            let msg = self.apply_use(&target);
            // Pick up what the server resolved (the schema a database defaults to, mostly).
            if let Err(e) = self.refresh().await {
                tracing::debug!("refreshing the Snowflake session after USE failed: {e:#}");
            }
            ctx.done(None, Some(msg), t0.elapsed());
            return Ok(());
        }
        self.write_result(sql, &bytes, ctx, &guard.token, t0).await
    }

    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        let mut req = req.clone();
        req.table = self.normalize(&req.table);
        let (sql, mut key) = Dialect::Snowflake.browse_sql(&req);
        let mut ctx = ctx.clone();
        ctx.statement = sql.clone();
        ctx.max_rows = req.limit;
        self.execute(&sql, &ctx).await?;
        sag_core::complete_browse_key(&req, &ctx, &mut key);
        Ok(BrowseInfo { sql, key })
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        let sql = Dialect::Snowflake.count_sql(&self.normalize(table), filter);
        let t = self.query(&sql).await?;
        Ok(t.rows.first().and_then(|r| r.first()).cloned().flatten().and_then(|v| v.trim().parse().ok()))
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            return Err(read_only_error());
        }
        if changes.is_empty() {
            return Ok(0);
        }
        let changes: Vec<Change> = changes
            .iter()
            .map(|c| {
                let mut c = c.clone();
                match &mut c {
                    Change::Update { table, .. } | Change::Insert { table, .. } | Change::Delete { table, .. } => {
                        *table = self.normalize(table)
                    }
                }
                c
            })
            .collect();
        let script = sql::apply_script(&changes);
        let t = self.query(&script.sql).await?;
        let result = t.rows.first().and_then(|r| r.first()).cloned().flatten().unwrap_or_default();
        // The block returns a VARCHAR; older accounts wrap it in quotes as a VARIANT.
        let result = result.trim().trim_matches('"');
        if result == "ok" {
            Ok(changes.len() as u64)
        } else {
            Err(anyhow::Error::new(DbError::new(format!("Nothing was saved: {result}"))))
        }
    }

    fn cancel(&self) {
        for t in self.inflight.lock().values() {
            t.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_expansion() {
        assert_eq!(expand_home("/a/b"), std::path::PathBuf::from("/a/b"));
        if let Some(h) = std::env::var_os("HOME") {
            assert_eq!(expand_home("~/k.p8"), std::path::Path::new(&h).join("k.p8"));
        }
    }
}
