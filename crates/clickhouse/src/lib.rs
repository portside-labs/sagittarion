//! ClickHouse over its HTTP interface.
//!
//! Results are requested as `TabSeparatedWithNamesAndTypes` and parsed as the body streams in: the first
//! line names the columns, the second gives their types, then one line per row. Values are stored
//! natively where the type allows (integers, floats, booleans) and as exact text otherwise.
//!
//! User statements run in an HTTP session (`session_id`) so `USE` and `SET` persist; metadata requests run
//! without a session so they never wait on (or are refused by) a busy session. Every user query gets a
//! `query_id`; stopping early (row limit, cancel) drops the stream and runs `KILL QUERY` for that id.

mod error;
mod meta;
mod tls;
mod tsv;
mod types;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use parking_lot::Mutex;
use reqwest::header::HeaderValue;
use sag_core::{
    Capabilities, Catalog, ColumnMeta, ConnectionConfig, DbError, DbKind, Dialect, Driver, ExecContext, ListRequest,
    NetTarget, ObjectKind, ObjectRef, ObjectSummary, RowWriter, ServerInfo, SslMode, TableDetails, TableRef, ValueKind,
};

pub use error::parse_exception;
use tsv::Lines;
use types::Plan;

const TSV_FORMAT: &str = "TabSeparatedWithNamesAndTypes";
/// Seconds a session survives without requests (the server's default `max_session_timeout` is 3600).
const SESSION_TIMEOUT: &str = "3600";
/// How long to wait for `KILL QUERY ... SYNC`.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest body kept for a binary output format.
const MAX_BINARY_OUTPUT: usize = 64 << 20;

/// Connects to ClickHouse at `target` (see [`sag_core::NetTarget`]).
pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    let tls = config.tls.mode.enabled();
    let driver = ClickHouseDriver::new(config, target, tls).await?;
    match driver.probe().await {
        Ok(()) => Ok(Arc::new(driver)),
        Err(e) if config.tls.mode == SslMode::Prefer && is_transport_error(&e) => {
            // Prefer: the server does not speak HTTPS on this port; fall back to plain HTTP.
            let driver = ClickHouseDriver::new(config, target, false).await?;
            driver.probe().await.map_err(|e2| e2.context(format!("HTTPS failed first: {e:#}")))?;
            Ok(Arc::new(driver))
        }
        Err(e) => Err(e),
    }
}

fn is_transport_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect() || r.is_request()))
}

/// What a request is for: user statements share the session, metadata runs session-less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    User,
    Meta,
}

pub struct ClickHouseDriver {
    client: reqwest::Client,
    /// `http(s)://host:port/`
    base: reqwest::Url,
    user: HeaderValue,
    key: HeaderValue,
    read_only: bool,
    /// The session user statements run in. Replaced if the server reports it locked by a lost query.
    session_id: Mutex<String>,
    session_timeout: Mutex<Option<&'static str>>,
    /// The database unqualified names resolve to; follows `USE`.
    database: Mutex<String>,
    /// Serializes user statements (a session runs one query at a time).
    exec_lock: tokio::sync::Mutex<()>,
    /// The query id of the user statement running now.
    current_query: Mutex<Option<String>>,
    info: Mutex<ServerInfo>,
    runtime: tokio::runtime::Handle,
    target_label: String,
}

impl ClickHouseDriver {
    async fn new(config: &ConnectionConfig, target: &NetTarget, tls: bool) -> anyhow::Result<Self> {
        let tls_host = target.tls_host.trim().trim_start_matches('[').trim_end_matches(']').to_string();
        let mut builder = reqwest::Client::builder()
            .http1_only()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(60))
            // ClickHouse closes idle keep-alive connections after 10 s by default; never reuse one that old.
            .pool_idle_timeout(Duration::from_secs(4))
            .user_agent(concat!("Sagittarion/", env!("CARGO_PKG_VERSION")));
        let mut url_host = target.host.trim().trim_start_matches('[').trim_end_matches(']').to_string();
        if target.is_tunneled() {
            builder = builder.no_proxy();
            if !tls_host.is_empty() && tls_host.parse::<IpAddr>().is_err() {
                // Keep the real name in the URL (SNI, certificate name, Host header) and point it at the tunnel.
                let addr = resolve(&url_host, target.port).await?;
                builder = builder.resolve(&tls_host, addr);
                url_host = tls_host.clone();
            }
        }
        if tls {
            let rustls_config = tls::client_config(&config.tls, &tls_host)?;
            builder = builder.use_preconfigured_tls(rustls_config);
        }
        let client = builder.build().context("creating the HTTP client")?;
        let host_part = if url_host.parse::<std::net::Ipv6Addr>().is_ok() { format!("[{url_host}]") } else { url_host };
        let scheme = if tls { "https" } else { "http" };
        let base = reqwest::Url::parse(&format!("{scheme}://{host_part}:{}/", target.port))
            .with_context(|| format!("invalid host {host_part}"))?;
        let user = if config.user.trim().is_empty() { "default" } else { config.user.trim() };
        let mut user = HeaderValue::from_bytes(user.as_bytes()).context("the user name contains invalid characters")?;
        user.set_sensitive(true);
        let mut key = HeaderValue::from_bytes(config.secrets.password.as_deref().unwrap_or("").as_bytes())
            .context("the password contains characters that cannot be sent in an HTTP header")?;
        key.set_sensitive(true);
        Ok(ClickHouseDriver {
            client,
            base,
            user,
            key,
            read_only: config.read_only,
            session_id: Mutex::new(new_session_id()),
            session_timeout: Mutex::new(Some(SESSION_TIMEOUT)),
            database: Mutex::new(config.database.trim().to_string()),
            exec_lock: tokio::sync::Mutex::new(()),
            current_query: Mutex::new(None),
            info: Mutex::new(ServerInfo {
                version: "ClickHouse".into(),
                label: config.target(),
                read_only: config.read_only,
                ..Default::default()
            }),
            runtime: tokio::runtime::Handle::current(),
            target_label: config.target(),
        })
    }

    /// Checks the server answers and reads its version; opens the session.
    async fn probe(&self) -> anyhow::Result<()> {
        let sql = "SELECT version(), timezone(), currentDatabase(), currentUser(), hostName()";
        let rows = match self.query_rows(sql, Purpose::User).await {
            Ok(r) => r,
            Err(e) if format!("{e:#}").contains("max_session_timeout") => {
                // The server allows shorter sessions than we ask for: use its default.
                *self.session_timeout.lock() = None;
                self.query_rows(sql, Purpose::User).await?
            }
            Err(e) => return Err(e),
        };
        let row = rows.into_iter().next().ok_or_else(|| anyhow!("ClickHouse returned no version"))?;
        let get = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
        let version = get(0);
        let db = get(2);
        {
            let mut d = self.database.lock();
            if d.is_empty() {
                *d = db.clone();
            }
        }
        let mut info = self.info.lock();
        info.version = format!("ClickHouse {}", short_version(&version));
        info.label = self.target_label.clone();
        info.database = Some(db);
        info.details = vec![
            ("Server version".into(), version),
            ("Time zone".into(), get(1)),
            ("User".into(), get(3)),
            ("Host".into(), get(4)),
            ("Protocol".into(), format!("{} (HTTP interface)", self.base.scheme().to_uppercase())),
        ];
        Ok(())
    }

    fn request(
        &self,
        sql: &str,
        purpose: Purpose,
        format: &str,
        query_id: Option<&str>,
        read_only: bool,
    ) -> reqwest::RequestBuilder {
        let mut url = self.base.clone();
        {
            let mut q = url.query_pairs_mut();
            let db = self.database.lock().clone();
            if !db.is_empty() {
                q.append_pair("database", &db);
            }
            q.append_pair("default_format", format);
            if purpose == Purpose::User {
                q.append_pair("session_id", &self.session_id.lock());
                if let Some(t) = *self.session_timeout.lock() {
                    q.append_pair("session_timeout", t);
                }
            }
            if let Some(id) = query_id {
                q.append_pair("query_id", id);
            }
            if self.read_only || read_only {
                q.append_pair("readonly", "2");
            }
        }
        self.client
            .post(url)
            .header("X-ClickHouse-User", self.user.clone())
            .header("X-ClickHouse-Key", self.key.clone())
            .body(sql.to_string())
    }

    /// Sends a request; turns an error response into a [`DbError`].
    async fn send(&self, req: reqwest::RequestBuilder, sql: &str) -> anyhow::Result<reqwest::Response> {
        let resp =
            req.send().await.map_err(|e| anyhow!(e).context(format!("cannot reach ClickHouse at {}", self.base)))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let code = resp.headers().get("x-clickhouse-exception-code").and_then(|v| v.to_str().ok()).map(str::to_string);
        let body = read_limited(resp, 1 << 20).await;
        let text = String::from_utf8_lossy(&body);
        if text.trim().is_empty() {
            let mut e = DbError::new(format!("ClickHouse answered HTTP {status}"));
            e.code = code;
            return Err(e.into());
        }
        Err(error::parse_exception(&text, Some(sql)).into())
    }

    /// Runs a small query and returns every row as text (`None` for NULL). For metadata.
    async fn query_rows(&self, sql: &str, purpose: Purpose) -> anyhow::Result<Vec<Vec<Option<String>>>> {
        let resp = self.send(self.request(sql, purpose, "TabSeparated", None, false), sql).await?;
        let body = resp.bytes().await.context("reading the ClickHouse response")?;
        let mut rows = Vec::new();
        let mut lines = Lines::new();
        let mut pos = 0;
        let mut push = |line: &[u8]| -> anyhow::Result<()> {
            if line.starts_with(b"Code: ") && error::find_exception(line).is_some() {
                return Err(error::parse_exception(&String::from_utf8_lossy(line), Some(sql)).into());
            }
            rows.push(tsv::split_owned(line));
            Ok(())
        };
        while let Some(line) = lines.next(&body, &mut pos) {
            push(line)?;
        }
        if let Some(rest) = lines.rest() {
            push(&rest)?;
        }
        Ok(rows)
    }

    /// Asks the server to stop the query; with `sync`, waits until it has.
    async fn kill(&self, query_id: &str, sync: bool) {
        let sql = format!(
            "KILL QUERY WHERE query_id = {}{}",
            Dialect::ClickHouse.string_literal(query_id),
            if sync { " SYNC" } else { " ASYNC" }
        );
        let req = self.request(&sql, Purpose::Meta, "TabSeparated", None, false);
        let fut = async {
            if let Ok(resp) = req.send().await {
                let _ = resp.bytes().await;
            }
        };
        let _ = tokio::time::timeout(KILL_TIMEOUT, fut).await;
    }

    async fn run(&self, sql: &str, ctx: &ExecContext, query_id: &str) -> anyhow::Result<()> {
        let t0 = Instant::now();
        let token = ctx.cancel_token().clone();
        let mut retried = false;
        let resp = loop {
            let req = self.request(sql, Purpose::User, TSV_FORMAT, Some(query_id), ctx.read_only);
            let res = tokio::select! {
                r = self.send(req, sql) => r,
                _ = token.cancelled() => {
                    self.kill(query_id, true).await;
                    return Err(DbError::new("Cancelled").into());
                }
            };
            match res {
                Err(e) if !retried && is_session_locked(&e) => {
                    // A query lost earlier still holds the session: continue in a fresh one.
                    retried = true;
                    *self.session_id.lock() = new_session_id();
                    ctx.notice("The previous ClickHouse session was still busy; continuing in a new session (session settings were reset).");
                }
                other => break other?,
            }
        };
        let format = resp.headers().get("x-clickhouse-format").and_then(|v| v.to_str().ok()).map(str::to_string);
        match format.as_deref() {
            None => self.finish_without_rows(resp, sql, ctx, t0).await,
            Some(TSV_FORMAT) => self.stream_tsv(resp, sql, ctx, query_id).await,
            Some(other) => self.stream_raw(resp, other, sql, ctx, query_id).await,
        }
    }

    /// DDL, INSERT, SET...: no output format, normally an empty body.
    async fn finish_without_rows(
        &self,
        resp: reqwest::Response,
        sql: &str,
        ctx: &ExecContext,
        t0: Instant,
    ) -> anyhow::Result<()> {
        let summary = resp.headers().get("x-clickhouse-summary").and_then(|v| v.to_str().ok()).map(str::to_string);
        let body = read_limited(resp, 1 << 20).await;
        if let Some(at) = error::find_exception(&body) {
            return Err(error::parse_exception(&String::from_utf8_lossy(&body[at..]), Some(sql)).into());
        }
        let written = summary.as_deref().and_then(|s| summary_field(s, "written_rows")).filter(|n| *n > 0);
        let message = if body.iter().any(|b| !b.is_ascii_whitespace()) {
            Some(String::from_utf8_lossy(&body).trim().to_string())
        } else {
            None
        };
        ctx.done(written, message, t0.elapsed());
        Ok(())
    }

    async fn stream_tsv(
        &self,
        mut resp: reqwest::Response,
        sql: &str,
        ctx: &ExecContext,
        query_id: &str,
    ) -> anyhow::Result<()> {
        enum Stop {
            Limit { more_in_buffer: bool },
            Cancel,
        }
        let token = ctx.cancel_token().clone();
        let mut lines = Lines::new();
        let mut names: Option<Vec<String>> = None;
        let mut writer: Option<(RowWriter, Vec<Plan>)> = None;
        let mut scratch: Vec<u8> = Vec::new();
        let mut stop: Option<Stop> = None;
        'read: loop {
            let chunk = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    stop = Some(Stop::Cancel);
                    break 'read;
                }
                c = resp.chunk() => c.context("reading the ClickHouse response")?,
            };
            let Some(chunk) = chunk else { break };
            let mut pos = 0;
            while let Some(line) = lines.next(&chunk, &mut pos) {
                match &mut writer {
                    Some((w, plans)) => match write_row(line, plans, w, &mut scratch) {
                        Some(true) => {}
                        Some(false) => {
                            stop = Some(if w.is_full() {
                                Stop::Limit { more_in_buffer: pos < chunk.len() }
                            } else {
                                Stop::Cancel
                            });
                            break 'read;
                        }
                        None => return Err(bad_line(line, plans.len(), sql)),
                    },
                    None => {
                        if let Some(at) = error::find_exception(line) {
                            return Err(error::parse_exception(&String::from_utf8_lossy(&line[at..]), Some(sql)).into());
                        }
                        match &names {
                            None => {
                                names =
                                    Some(tsv::split_owned(line).into_iter().map(Option::unwrap_or_default).collect())
                            }
                            Some(n) => {
                                let type_names: Vec<String> =
                                    tsv::split_owned(line).into_iter().map(Option::unwrap_or_default).collect();
                                if type_names.len() != n.len() {
                                    bail!("ClickHouse sent {} column types for {} columns", type_names.len(), n.len());
                                }
                                let (metas, plans): (Vec<ColumnMeta>, Vec<Plan>) =
                                    n.iter().zip(&type_names).map(|(n, t)| types::column_meta(n, t)).unzip();
                                let w = ctx.rows(metas);
                                if w.is_full() {
                                    // A limit of zero rows.
                                    writer = Some((w, plans));
                                    stop = Some(Stop::Limit { more_in_buffer: true });
                                    break 'read;
                                }
                                writer = Some((w, plans));
                            }
                        }
                    }
                }
            }
        }
        match stop {
            None => {
                // The stream ended. Anything after the last newline is an exception or a final row.
                if let Some(rest) = lines.rest() {
                    if let Some(at) = error::find_exception(&rest) {
                        return Err(error::parse_exception(&String::from_utf8_lossy(&rest[at..]), Some(sql)).into());
                    }
                    if let Some((w, plans)) = &mut writer
                        && write_row(&rest, plans, w, &mut scratch).is_none()
                    {
                        return Err(bad_line(&rest, plans.len(), sql));
                    }
                }
                match writer {
                    Some((w, _)) => w.finish(false),
                    None => {
                        // Names without types (or nothing at all): nothing to show as rows.
                        ctx.done(None, None, Duration::ZERO);
                    }
                }
            }
            Some(Stop::Limit { more_in_buffer }) => {
                let more = more_in_buffer || lines.has_partial() || {
                    // Is there anything after the last row we kept? Peek briefly.
                    match tokio::time::timeout(Duration::from_millis(50), resp.chunk()).await {
                        Ok(Ok(Some(_))) => true,
                        Ok(Ok(None)) => false,
                        Ok(Err(_)) => false,
                        Err(_) => true,
                    }
                };
                drop(resp);
                if more {
                    self.kill(query_id, true).await;
                }
                if let Some((w, _)) = writer {
                    w.finish(more);
                }
            }
            Some(Stop::Cancel) => {
                drop(resp);
                self.kill(query_id, true).await;
                match writer {
                    Some((w, _)) => w.finish(false),
                    None => return Err(DbError::new("Cancelled").into()),
                }
            }
        }
        Ok(())
    }

    /// Output in a format the statement chose (`FORMAT JSONEachRow`...): one text column, a row per line.
    /// Binary formats become one binary cell.
    async fn stream_raw(
        &self,
        mut resp: reqwest::Response,
        format: &str,
        sql: &str,
        ctx: &ExecContext,
        query_id: &str,
    ) -> anyhow::Result<()> {
        let token = ctx.cancel_token().clone();
        if is_binary_format(format) {
            let mut data: Vec<u8> = Vec::new();
            let mut truncated = false;
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = token.cancelled() => { truncated = true; break; }
                    c = resp.chunk() => c.context("reading the ClickHouse response")?,
                };
                let Some(chunk) = chunk else { break };
                if data.len() + chunk.len() > MAX_BINARY_OUTPUT {
                    truncated = true;
                    break;
                }
                data.extend_from_slice(&chunk);
            }
            if truncated {
                drop(resp);
                self.kill(query_id, true).await;
            }
            let mut w = ctx.rows(vec![ColumnMeta::new(format, format, ValueKind::Binary)]);
            w.col(0).push_bytes(&data);
            w.end_row();
            w.finish(truncated);
            return Ok(());
        }
        let mut w = ctx.rows(vec![ColumnMeta::new(format, "String", ValueKind::Text)]);
        let mut lines = Lines::new();
        let mut stopped = false;
        let mut more = false;
        'read: loop {
            let chunk = tokio::select! {
                biased;
                _ = token.cancelled() => { stopped = true; break 'read; }
                c = resp.chunk() => c.context("reading the ClickHouse response")?,
            };
            let Some(chunk) = chunk else { break };
            let mut pos = 0;
            while let Some(line) = lines.next(&chunk, &mut pos) {
                if line.starts_with(b"Code: ") && error::find_exception(line).is_some() {
                    return Err(error::parse_exception(&String::from_utf8_lossy(line), Some(sql)).into());
                }
                w.col(0).push_text_bytes(line);
                if !w.end_row() {
                    stopped = true;
                    more = w.is_full();
                    break 'read;
                }
            }
        }
        if stopped {
            drop(resp);
            self.kill(query_id, true).await;
        } else if let Some(rest) = lines.rest() {
            if rest.starts_with(b"Code: ") && error::find_exception(&rest).is_some() {
                return Err(error::parse_exception(&String::from_utf8_lossy(&rest), Some(sql)).into());
            }
            w.col(0).push_text_bytes(&rest);
            w.end_row();
        }
        w.finish(more);
        Ok(())
    }

    /// After `USE`, reads the session's database so later requests (and the sidebar) follow it.
    async fn refresh_database(&self) {
        let req = {
            let mut url = self.base.clone();
            url.query_pairs_mut()
                .append_pair("default_format", "TabSeparated")
                .append_pair("session_id", &self.session_id.lock());
            self.client
                .post(url)
                .header("X-ClickHouse-User", self.user.clone())
                .header("X-ClickHouse-Key", self.key.clone())
                .body("SELECT currentDatabase()")
        };
        if let Ok(resp) = req.send().await
            && resp.status().is_success()
            && let Ok(body) = resp.bytes().await
        {
            let db = tsv::split_owned(body.strip_suffix(b"\n").unwrap_or(&body)).into_iter().next().flatten();
            if let Some(db) = db.filter(|d| !d.is_empty()) {
                *self.database.lock() = db.clone();
                self.info.lock().database = Some(db);
            }
        }
    }

    pub(crate) fn current_database(&self) -> String {
        let d = self.database.lock().clone();
        if d.is_empty() { "default".into() } else { d }
    }
}

/// Writes one TSV row. `Some(continue?)`, or `None` when the line does not have one field per column.
#[inline]
fn write_row(line: &[u8], plans: &[Plan], w: &mut RowWriter, scratch: &mut Vec<u8>) -> Option<bool> {
    let n = plans.len();
    // Check the shape first so a malformed line (an exception) leaves no partial row behind.
    if memchr::memchr_iter(b'\t', line).count() + 1 != n {
        return None;
    }
    if n == 1 && line.starts_with(b"Code: ") && error::find_exception(line).is_some() {
        return None;
    }
    let mut start = 0usize;
    for (i, plan) in plans.iter().enumerate() {
        let end = if i + 1 == n {
            line.len()
        } else {
            // The count above guarantees the separator exists.
            start + memchr::memchr(b'\t', &line[start..]).unwrap_or(line.len() - start)
        };
        let field = &line[start..end];
        start = end + 1;
        let col = w.col(i);
        if tsv::is_null(field) {
            col.push_null();
            continue;
        }
        match plan {
            Plan::Int => match tsv::parse_i64(field) {
                Some(v) => col.push_i64(v),
                None => push_text(col, field, scratch),
            },
            Plan::UInt => match tsv::parse_u64(field) {
                Some(v) => col.push_u64(v),
                None => push_text(col, field, scratch),
            },
            Plan::Float => match tsv::parse_f64(field) {
                Some(v) => col.push_f64(v),
                None => push_text(col, field, scratch),
            },
            Plan::Bool => match field {
                b"true" | b"1" => col.push_bool(true),
                b"false" | b"0" => col.push_bool(false),
                _ => push_text(col, field, scratch),
            },
            Plan::Text => push_text(col, field, scratch),
        }
    }
    Some(w.end_row())
}

#[inline]
fn push_text(col: &mut sag_core::ColumnBuilder, field: &[u8], scratch: &mut Vec<u8>) {
    let bytes = tsv::unescape_into(field, scratch);
    match std::str::from_utf8(bytes) {
        Ok(s) => col.push_str(s),
        // A String column holding binary data.
        Err(_) => col.push_bytes(bytes),
    }
}

fn bad_line(line: &[u8], columns: usize, sql: &str) -> anyhow::Error {
    if let Some(at) = error::find_exception(line) {
        return error::parse_exception(&String::from_utf8_lossy(&line[at..]), Some(sql)).into();
    }
    let preview: String = String::from_utf8_lossy(&line[..line.len().min(200)]).into_owned();
    anyhow!("unexpected line in ClickHouse output (expected {columns} fields): {preview}")
}

fn is_session_locked(e: &anyhow::Error) -> bool {
    e.downcast_ref::<DbError>().and_then(|d| d.code.as_deref()).is_some_and(|c| c.starts_with("373"))
}

fn new_session_id() -> String {
    format!("sagittarion-{}", uuid::Uuid::new_v4())
}

/// `24.8.14.39` → `24.8.14`.
fn short_version(v: &str) -> String {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() > 3 { parts[..3].join(".") } else { v.to_string() }
}

fn is_binary_format(format: &str) -> bool {
    format.starts_with("RowBinary")
        || format.starts_with("Protobuf")
        || format.starts_with("Arrow")
        || matches!(format, "Native" | "Parquet" | "ORC" | "Avro" | "CapnProto" | "MsgPack" | "BSONEachRow" | "Npy")
}

/// Reads `"key":"123"` out of the `X-ClickHouse-Summary` header.
fn summary_field(summary: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let i = summary.find(&pat)? + pat.len();
    let rest = summary[i..].trim_start().trim_start_matches('"');
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

async fn read_limited(mut resp: reqwest::Response, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = limit.saturating_sub(out.len());
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= limit {
            break;
        }
    }
    out
}

async fn resolve(host: &str, port: u16) -> anyhow::Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("cannot resolve {host}"))?
        .next()
        .ok_or_else(|| anyhow!("cannot resolve {host}"))
}

/// The first keyword of a statement, skipping comments and whitespace.
fn first_keyword(sql: &str) -> String {
    let mut s = sql.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("").trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.find("*/").map(|i| &rest[i + 2..]).unwrap_or("").trim_start();
        } else if let Some(rest) = s.strip_prefix('#') {
            s = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("").trim_start();
        } else {
            break;
        }
    }
    s.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_uppercase()
}

#[async_trait]
impl Driver for ClickHouseDriver {
    fn kind(&self) -> DbKind {
        DbKind::ClickHouse
    }

    fn info(&self) -> ServerInfo {
        self.info.lock().clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::ClickHouse,
            object_kinds: vec![
                ObjectKind::Table,
                ObjectKind::View,
                ObjectKind::MaterializedView,
                ObjectKind::Dictionary,
                ObjectKind::Function,
            ],
            edit: false,
            transactions: false,
            explain: Some("EXPLAIN "),
            sql_filter: true,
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

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        meta::definition(self, obj).await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let _guard = self.exec_lock.lock().await;
        let query_id = uuid::Uuid::new_v4().to_string();
        *self.current_query.lock() = Some(query_id.clone());
        let res = self.run(sql, ctx, &query_id).await;
        *self.current_query.lock() = None;
        if res.is_ok() && first_keyword(sql) == "USE" {
            self.refresh_database().await;
        }
        res
    }

    fn cancel(&self) {
        let Some(id) = self.current_query.lock().clone() else { return };
        let me = KillHandle {
            client: self.client.clone(),
            base: self.base.clone(),
            user: self.user.clone(),
            key: self.key.clone(),
        };
        self.runtime.spawn(async move { me.kill(&id).await });
    }

    async fn close(&self) {
        let _guard = self.exec_lock.lock().await;
        // Free the server-side session right away rather than letting it time out.
        let mut url = self.base.clone();
        url.query_pairs_mut().append_pair("session_id", &self.session_id.lock()).append_pair("close_session", "1");
        let req = self
            .client
            .post(url)
            .header("X-ClickHouse-User", self.user.clone())
            .header("X-ClickHouse-Key", self.key.clone())
            .body("SELECT 1");
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            if let Ok(r) = req.send().await {
                let _ = r.bytes().await;
            }
        })
        .await;
    }
}

/// What `cancel()` needs to send `KILL QUERY` from a spawned task.
struct KillHandle {
    client: reqwest::Client,
    base: reqwest::Url,
    user: HeaderValue,
    key: HeaderValue,
}

impl KillHandle {
    async fn kill(&self, query_id: &str) {
        let sql = format!("KILL QUERY WHERE query_id = {} ASYNC", Dialect::ClickHouse.string_literal(query_id));
        let mut url = self.base.clone();
        url.query_pairs_mut().append_pair("default_format", "TabSeparated");
        let req = self
            .client
            .post(url)
            .header("X-ClickHouse-User", self.user.clone())
            .header("X-ClickHouse-Key", self.key.clone())
            .body(sql);
        let _ = tokio::time::timeout(KILL_TIMEOUT, async {
            if let Ok(r) = req.send().await {
                let _ = r.bytes().await;
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag_core::{Cell, Outcome, Run};

    fn rows_of(lines: &[&str], types: &[&str], max_rows: Option<u64>) -> (Arc<sag_core::ResultSet>, usize) {
        let run = Arc::new(Run::default());
        let mut ctx = ExecContext::new(run.clone(), "q");
        ctx.max_rows = max_rows;
        let (metas, plans): (Vec<ColumnMeta>, Vec<Plan>) =
            types.iter().enumerate().map(|(i, t)| types::column_meta(&format!("c{i}"), t)).unzip();
        let mut w = ctx.rows(metas);
        let mut scratch = Vec::new();
        let mut n = 0;
        for l in lines {
            n += 1;
            if !write_row(l.as_bytes(), &plans, &mut w, &mut scratch).unwrap() {
                break;
            }
        }
        w.finish(false);
        let Outcome::Rows(rs) = run.outcomes().remove(0) else { panic!() };
        (rs, n)
    }

    #[test]
    fn writes_typed_rows() {
        let (rs, _) = rows_of(
            &[
                "1\t18446744073709551615\t1.5\ttrue\ta\\tb\t\\N\t170141183460469231731687303715884105727",
                "-2\t0\tnan\tfalse\t\\\\N\t2024-01-02\t1",
            ],
            &["Int64", "UInt64", "Float64", "Bool", "String", "Nullable(Date)", "Int128"],
            None,
        );
        let s = rs.snapshot();
        assert_eq!(s.rows, 2);
        assert_eq!(s.cell(0, 0), Cell::Int(1));
        assert_eq!(s.cell(0, 1), Cell::UInt(u64::MAX));
        assert_eq!(s.cell(0, 2), Cell::Float(1.5));
        assert_eq!(s.cell(0, 3), Cell::Bool(true));
        assert_eq!(s.cell(0, 4), Cell::Text("a\tb"));
        assert_eq!(s.cell(0, 5), Cell::Null);
        assert_eq!(s.cell(0, 6), Cell::Text("170141183460469231731687303715884105727"));
        assert_eq!(s.cell(1, 0), Cell::Int(-2));
        assert!(matches!(s.cell(1, 2), Cell::Float(f) if f.is_nan()));
        assert_eq!(s.cell(1, 3), Cell::Bool(false));
        assert_eq!(s.cell(1, 4), Cell::Text("\\N"));
        assert_eq!(s.cell(1, 5), Cell::Text("2024-01-02"));
        assert_eq!(rs.columns[1].kind, ValueKind::Int);
        assert_eq!(rs.columns[5].kind, ValueKind::Date);
        assert_eq!(rs.columns[5].nullable, Some(true));
        assert_eq!(rs.columns[6].kind, ValueKind::Int);
    }

    #[test]
    fn rejects_malformed_rows_and_exceptions() {
        let plans = [Plan::Int, Plan::Text];
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run, "q");
        let mut w = ctx.rows(vec![ColumnMeta::text("a"), ColumnMeta::text("b")]);
        let mut scratch = Vec::new();
        assert!(write_row(b"Code: 395. DB::Exception: boom. (X) (version 1)", &plans, &mut w, &mut scratch).is_none());
        assert!(write_row(b"1\t2\t3", &plans, &mut w, &mut scratch).is_none());
        assert_eq!(w.rows(), 0);
        let one = [Plan::Text];
        assert!(write_row(b"Code: 395. DB::Exception: boom", &one, &mut w, &mut scratch).is_none());
        let e = bad_line(b"Code: 395. DB::Exception: boom. (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO)", 2, "q");
        assert_eq!(
            e.downcast_ref::<DbError>().unwrap().code.as_deref(),
            Some("395 (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO)")
        );
    }

    #[test]
    fn stops_at_the_limit() {
        let lines: Vec<String> = (0..100).map(|i| format!("{i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (rs, n) = rows_of(&refs, &["UInt64"], Some(10));
        assert_eq!(n, 10);
        assert_eq!(rs.snapshot().rows, 10);
    }

    #[test]
    fn helpers() {
        assert_eq!(summary_field(r#"{"read_rows":"10","written_rows":"7"}"#, "written_rows"), Some(7));
        assert_eq!(summary_field(r#"{"read_rows":"10"}"#, "written_rows"), None);
        assert_eq!(short_version("24.8.14.39"), "24.8.14");
        assert_eq!(first_keyword("  -- hi\n/* x */ use db"), "USE");
        assert_eq!(first_keyword("SELECT 1"), "SELECT");
        assert!(is_binary_format("RowBinaryWithNamesAndTypes"));
        assert!(is_binary_format("Parquet"));
        assert!(!is_binary_format("JSONEachRow"));
    }
}
