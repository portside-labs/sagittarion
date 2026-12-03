//! Turso / libSQL driver, speaking Hrana over HTTP (no libSQL client library: it bundles its own SQLite).
//!
//! * Statements run on one Hrana *stream* (one server-side SQLite connection) per driver, so `BEGIN … COMMIT`
//!   spans statements. The driver keeps the stream's baton; while a transaction is open a background task
//!   pings the stream so it does not expire (sqld drops streams after ~10 s of inactivity). Outside a
//!   transaction an idle stream is simply abandoned and a new one starts with the next statement.
//! * Statements stream through `POST /v3/cursor` (rows are written into the result while they arrive). Each
//!   cursor batch carries a second step guarded by `is_autocommit`, so every round trip also reports whether
//!   a transaction is open. Servers without Hrana 3 fall back to `POST /v2/pipeline`.
//! * Metadata runs on short-lived streams of its own, so the sidebar never waits for a running query.
//! * Cancelling drops the HTTP request; sqld stops the statement when the connection closes. The stream is
//!   then discarded (an open transaction on it is lost, and the user is told).

mod hrana;
mod meta;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use hrana::{
    BatchResult, BatchStep, Client, Condition, CursorRequest, CursorState, HttpFailure, LineBuffer, PipelineRequest,
    PipelineResponse, Proto, Request, ResultSink, Stmt, StmtResult,
};
use sag_core::{
    Capabilities, Catalog, Change, ConnectionConfig, DbError, DbKind, Dialect, Driver, ExecContext, ListRequest,
    ObjectKind, ObjectRef, ObjectSummary, ServerInfo, TableDetails, TableRef, redact_url,
};
use tokio_util::sync::CancellationToken;

/// Streams idle longer than this are not reused outside a transaction (the server expires them at ~10 s).
const STREAM_REUSE: Duration = Duration::from_secs(7);
/// How often an open transaction's stream is pinged.
const KEEPALIVE: Duration = Duration::from_secs(3);

/// Opens a Turso / libSQL database at `config.url` (`libsql://…`, `https://…`, `http://…`), authenticating
/// with `config.secrets.token` (or an `authToken` query parameter in the URL).
pub async fn connect(config: &ConnectionConfig) -> anyhow::Result<Arc<dyn Driver>> {
    Ok(Arc::new(TursoDriver::connect(config).await?))
}

/// The Hrana stream user statements run on.
#[derive(Debug)]
struct Session {
    baton: Option<String>,
    base_url: Option<String>,
    last_used: Instant,
    in_tx: bool,
}

impl Session {
    fn reset(&mut self) {
        self.baton = None;
        self.base_url = None;
        self.in_tx = false;
    }
}

pub struct TursoDriver {
    client: Arc<Client>,
    proto: Proto,
    /// `/v3/cursor` works; cleared when the server answers 404.
    cursor: AtomicBool,
    session: Arc<tokio::sync::Mutex<Session>>,
    in_tx: Arc<AtomicBool>,
    keepalive: Arc<AtomicBool>,
    /// Cancels the statement running now (set by `execute`, fired by `cancel`).
    running: parking_lot::Mutex<Option<CancellationToken>>,
    read_only: bool,
    info: ServerInfo,
}

/// The HTTP base URL and token for a configured URL: `libsql://` and `wss://` become `https://`, `ws://`
/// becomes `http://`; an `authToken` query parameter is taken out and used as the token.
pub fn normalize_url(url: &str) -> anyhow::Result<(String, Option<String>)> {
    let url = url.trim();
    if url.is_empty() {
        anyhow::bail!("Enter the database URL, e.g. libsql://my-db-my-org.turso.io");
    }
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => ("https".to_string(), url),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let mut token = None;
    let mut insecure = false;
    for kv in query.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "authToken" | "auth_token" => token = Some(v.to_string()),
            "tls" => insecure = v == "0" || v == "false",
            _ => {}
        }
    }
    let scheme = match scheme.as_str() {
        "libsql" | "wss" | "https" => {
            if insecure {
                "http"
            } else {
                "https"
            }
        }
        "ws" | "http" => "http",
        other => anyhow::bail!("Unsupported URL scheme `{other}://`; use libsql://, https:// or http://"),
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        anyhow::bail!("The URL has no host");
    }
    Ok((format!("{scheme}://{rest}"), token))
}

impl TursoDriver {
    pub async fn connect(config: &ConnectionConfig) -> anyhow::Result<Self> {
        let (base, url_token) = normalize_url(&config.url)?;
        let token = config.secrets.token.clone().filter(|t| !t.trim().is_empty()).or(url_token);
        let client = Client::new(base.clone(), token)?;

        // Find the protocol version, check the token and read the SQLite version in one request.
        let probe = PipelineRequest {
            baton: None,
            requests: vec![Request::Execute { stmt: Stmt::new("SELECT sqlite_version()") }, Request::Close],
        };
        let mut proto = Proto::V3;
        let body = match client.pipeline(Proto::V3, None, &probe).await? {
            Ok(b) => b,
            Err(f) if f.status == 404 => {
                proto = Proto::V2;
                match client.pipeline(Proto::V2, None, &probe).await? {
                    Ok(b) => b,
                    Err(f) if f.status == 404 => {
                        anyhow::bail!("{base} does not speak Hrana over HTTP (no /v3/pipeline or /v2/pipeline)")
                    }
                    Err(f) => return Err(f.into_error("SELECT sqlite_version()")),
                }
            }
            Err(f) => return Err(f.into_error("SELECT sqlite_version()")),
        };
        let resp: PipelineResponse<'_> = serde_json::from_slice(&body)?;
        let sqlite_version = resp
            .results
            .into_iter()
            .next()
            .and_then(|r| r.into_response().ok())
            .and_then(|r| r.result)
            .and_then(|raw| serde_json::from_str::<StmtResult<'_>>(raw.get()).ok().map(|s| hrana::owned_rows(s.rows)))
            .and_then(|r| r.ok())
            .and_then(|rows| rows.into_iter().next())
            .and_then(|r| r.into_iter().next())
            .map(|v| v.to_plain())
            .unwrap_or_default();

        let host = base.split_once("://").map(|(_, h)| h).unwrap_or(&base).to_string();
        let info = ServerInfo {
            version: if sqlite_version.is_empty() {
                "libSQL".into()
            } else {
                format!("libSQL (SQLite {sqlite_version})")
            },
            label: host,
            details: vec![
                ("URL".into(), redact_token(&redact_url(&config.url))),
                ("Protocol".into(), proto.label().into()),
            ],
            read_only: config.read_only,
            database: None,
        };
        Ok(TursoDriver {
            client,
            proto,
            cursor: AtomicBool::new(proto == Proto::V3),
            session: Arc::new(tokio::sync::Mutex::new(Session {
                baton: None,
                base_url: None,
                last_used: Instant::now(),
                in_tx: false,
            })),
            in_tx: Arc::new(AtomicBool::new(false)),
            keepalive: Arc::new(AtomicBool::new(false)),
            running: parking_lot::Mutex::new(None),
            read_only: config.read_only,
            info,
        })
    }

    /// Runs `sql` on the session stream through the cursor endpoint, streaming rows into `ctx`.
    async fn exec_cursor(
        &self,
        sess: &mut Session,
        sql: &str,
        ctx: &ExecContext,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Option<()>> {
        let t0 = Instant::now();
        let was_in_tx = sess.in_tx;
        let body = serde_json::to_vec(&CursorRequest {
            baton: sess.baton.as_deref(),
            batch: hrana::Batch {
                steps: vec![
                    BatchStep { condition: None, stmt: Stmt::new(sql) },
                    // Runs only outside a transaction: tells whether one is open after the statement.
                    BatchStep { condition: Some(Condition::IsAutocommit), stmt: Stmt::new("SELECT 1") },
                ],
            },
        })?;
        let post = self.client.post(sess.base_url.as_deref(), "/v3/cursor", body);
        let resp = tokio::select! {
            r = post => r?,
            _ = cancelled(ctx, cancel) => {
                self.lose_session(sess, ctx, was_in_tx);
                return Err(cancelled_error());
            }
        };
        let resp = match resp {
            Ok(r) => r,
            Err(f) if f.status == 404 => {
                // No cursor endpoint: use the pipeline from now on.
                self.cursor.store(false, Ordering::Relaxed);
                return Ok(None);
            }
            Err(f) => return Err(self.stream_failure(sess, f, sql)),
        };

        let read_only_stmt = !hrana::is_write(sql);
        let mut state = CursorState::new(ctx);
        let mut lines = LineBuffer::default();
        let mut stream = resp.bytes_stream();
        let mut aborted = false;
        loop {
            let chunk = tokio::select! {
                c = stream.next() => c,
                _ = cancelled(ctx, cancel) => { aborted = true; break; }
            };
            match chunk {
                None => break,
                Some(Err(e)) => {
                    sess.reset();
                    self.in_tx.store(false, Ordering::Relaxed);
                    if let Some(sink) = state.sink.take() {
                        sink.finish(0, t0.elapsed(), sql, false);
                    }
                    anyhow::bail!("Turso response failed: {e}");
                }
                Some(Ok(bytes)) => {
                    if let Err(e) = lines.feed(&bytes, |l| state.line(l)) {
                        sess.reset();
                        return Err(e);
                    }
                }
            }
            // Stop reading once the result is full. A query outside a transaction simply drops the stream; inside
            // a transaction, or for a statement that writes (INSERT … RETURNING), the rest is read and discarded
            // so the transaction and the write are not cut short.
            if state.stopped() && ((!was_in_tx && read_only_stmt) || ctx.is_cancelled()) {
                aborted = true;
                break;
            }
        }
        if !aborted {
            lines.finish(|l| state.line(l))?;
        }
        let fully_read = !aborted;
        if aborted {
            // The stream's state is unknown now; start a new one next time.
            self.lose_session(sess, ctx, was_in_tx && ctx.is_cancelled());
        } else {
            sess.baton = state.baton.take();
            sess.base_url = state.base_url.take();
            sess.in_tx = !state.autocommit;
        }
        let elapsed = t0.elapsed();
        if aborted && (ctx.is_cancelled() || cancel.is_cancelled()) {
            // Keep the rows that arrived (marked cancelled), but report the statement as cancelled.
            if let Some(sink) = state.sink.take().filter(|s| s.has_columns()) {
                sink.finish(0, elapsed, sql, false);
            }
            return Err(cancelled_error());
        }
        if let Some(e) = state.error.take() {
            if let Some(sink) = state.sink.take().filter(|s| s.has_columns()) {
                sink.finish(0, elapsed, sql, fully_read);
            }
            return Err(e.to_db_error(sql).into());
        }
        match state.sink.take() {
            Some(sink) => sink.finish(state.affected, elapsed, sql, fully_read),
            None if aborted => {}
            None => ctx.done(None, None, elapsed),
        }
        Ok(Some(()))
    }

    /// Runs `sql` on the session stream when the server has the cursor endpoint. A read goes through the
    /// pipeline first: sqld answers it in one buffered response far faster than it streams cursor rows. Only
    /// when that response would be too large is the read run again as a cursor, which streams any size.
    async fn exec_streaming(
        &self,
        sess: &mut Session,
        sql: &str,
        ctx: &ExecContext,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        if !hrana::is_write(sql) {
            let before = ctx.run.outcome_count();
            match self.exec_pipeline(sess, sql, ctx, cancel).await {
                Err(e)
                    if ctx.run.outcome_count() == before
                        && e.downcast_ref::<DbError>()
                            .is_some_and(|d| d.code.as_deref() == Some("RESPONSE_TOO_LARGE")) => {}
                other => return other,
            }
        }
        match self.exec_cursor(sess, sql, ctx, cancel).await? {
            Some(()) => Ok(()),
            None => self.exec_pipeline(sess, sql, ctx, cancel).await,
        }
    }

    /// Runs `sql` on the session stream through the pipeline endpoint (Hrana 2, or no cursor support).
    async fn exec_pipeline(
        &self,
        sess: &mut Session,
        sql: &str,
        ctx: &ExecContext,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let t0 = Instant::now();
        let was_in_tx = sess.in_tx;
        let mut requests = vec![Request::Execute { stmt: Stmt::new(sql) }];
        if self.proto == Proto::V3 {
            requests.push(Request::GetAutocommit);
        }
        let req = PipelineRequest { baton: sess.baton.as_deref(), requests };
        let fut = self.client.pipeline(self.proto, sess.base_url.as_deref(), &req);
        let body = tokio::select! {
            r = fut => r?,
            _ = cancelled(ctx, cancel) => {
                self.lose_session(sess, ctx, was_in_tx);
                return Err(cancelled_error());
            }
        };
        let body = match body {
            Ok(b) => b,
            Err(f) => return Err(self.stream_failure(sess, f, sql)),
        };
        let resp: PipelineResponse<'_> = serde_json::from_slice(&body)?;
        sess.baton = resp.baton;
        sess.base_url = resp.base_url;
        let mut results = resp.results.into_iter();
        let first = results.next().ok_or_else(|| anyhow::anyhow!("empty pipeline response"))?;
        if self.proto == Proto::V3 {
            if let Some(ac) = results.next().and_then(|r| r.into_response().ok()).and_then(|r| r.is_autocommit) {
                sess.in_tx = !ac;
            }
        } else {
            // Hrana 2 cannot ask; follow the statements that open and close transactions.
            let kw = hrana::keywords(sql, 2);
            match kw.first().map(String::as_str) {
                Some("BEGIN") | Some("SAVEPOINT") => sess.in_tx = true,
                Some("COMMIT") | Some("END") => sess.in_tx = false,
                Some("ROLLBACK") if kw.get(1).map(String::as_str) != Some("TO") => sess.in_tx = false,
                _ => {}
            }
        }
        let response = first.into_response().map_err(|e| anyhow::Error::from(e.to_db_error(sql)))?;
        let raw = response.result.ok_or_else(|| anyhow::anyhow!("execute response without result"))?;
        let res: StmtResult<'_> = serde_json::from_str(raw.get())?;
        let mut sink = ResultSink::new(ctx, res.cols);
        hrana::rows_into_sink(res.rows, &mut sink)?;
        sink.finish(res.affected_row_count, t0.elapsed(), sql, true);
        Ok(())
    }

    /// An HTTP failure on the session stream. A vanished stream means a lost transaction.
    fn stream_failure(&self, sess: &mut Session, f: HttpFailure, sql: &str) -> anyhow::Error {
        if f.is_stream_gone() {
            let had_tx = sess.in_tx;
            sess.reset();
            self.in_tx.store(false, Ordering::Relaxed);
            if had_tx {
                return DbError::new(
                    "The Turso session expired; the open transaction was rolled back by the server. Run the \
                     statement again to continue without it.",
                )
                .with_code(f.error.code.unwrap_or_else(|| "STREAM_EXPIRED".into()))
                .into();
            }
        }
        f.into_error(sql)
    }

    /// Forgets the session stream after an aborted request.
    fn lose_session(&self, sess: &mut Session, ctx: &ExecContext, tell: bool) {
        if tell && sess.in_tx {
            ctx.notice("The open transaction was lost when the statement was cancelled (the server rolls it back).");
        }
        sess.reset();
        self.in_tx.store(false, Ordering::Relaxed);
    }

    /// Keeps the session stream alive while a transaction is open. Call with the session locked.
    fn ensure_keepalive(&self, sess: &Session) {
        if !sess.in_tx || self.keepalive.swap(true, Ordering::AcqRel) {
            return;
        }
        let session = Arc::downgrade(&self.session);
        let client = self.client.clone();
        let flag = self.keepalive.clone();
        let in_tx = self.in_tx.clone();
        let proto = self.proto;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(KEEPALIVE).await;
                let Some(session) = session.upgrade() else {
                    flag.store(false, Ordering::Release);
                    return;
                };
                let mut s = session.lock().await;
                if !s.in_tx || s.baton.is_none() {
                    flag.store(false, Ordering::Release);
                    return;
                }
                if s.last_used.elapsed() < KEEPALIVE {
                    continue;
                }
                let requests = match proto {
                    Proto::V3 => vec![Request::GetAutocommit],
                    Proto::V2 => vec![Request::Execute { stmt: Stmt::new("SELECT 1") }],
                };
                let req = PipelineRequest { baton: s.baton.as_deref(), requests };
                let ok = match client.pipeline(proto, s.base_url.as_deref(), &req).await {
                    Ok(Ok(body)) => match serde_json::from_slice::<PipelineResponse<'_>>(&body) {
                        Ok(resp) => {
                            let ac = resp
                                .results
                                .into_iter()
                                .next()
                                .and_then(|r| r.into_response().ok())
                                .and_then(|r| r.is_autocommit);
                            s.baton = resp.baton;
                            s.base_url = resp.base_url;
                            if ac == Some(true) {
                                s.in_tx = false;
                            }
                            s.baton.is_some()
                        }
                        Err(_) => false,
                    },
                    _ => false,
                };
                s.last_used = Instant::now();
                if !ok {
                    s.reset();
                }
                in_tx.store(s.in_tx, Ordering::Relaxed);
                if !s.in_tx {
                    flag.store(false, Ordering::Release);
                    return;
                }
            }
        });
    }

    /// Runs statements on a fresh stream (closed at the end) and returns each one's result.
    pub(crate) async fn run_fresh(
        &self,
        stmts: Vec<Stmt<'_>>,
    ) -> anyhow::Result<Vec<Result<meta::Rows, hrana::HranaError>>> {
        let n = stmts.len();
        let mut requests: Vec<Request<'_>> = stmts.into_iter().map(|stmt| Request::Execute { stmt }).collect();
        requests.push(Request::Close);
        let req = PipelineRequest { baton: None, requests };
        let body = match self.client.pipeline(self.proto, None, &req).await? {
            Ok(b) => b,
            Err(f) => return Err(f.into_error("")),
        };
        let resp: PipelineResponse<'_> = serde_json::from_slice(&body)?;
        let mut out = Vec::with_capacity(n);
        for r in resp.results.into_iter().take(n) {
            out.push(match r.into_response() {
                Ok(resp) => {
                    let raw = resp.result.ok_or_else(|| anyhow::anyhow!("execute response without result"))?;
                    let res: StmtResult<'_> = serde_json::from_str(raw.get())?;
                    Ok(meta::Rows {
                        cols: res.cols.into_iter().map(|c| c.name.unwrap_or_default()).collect(),
                        rows: hrana::owned_rows(res.rows)?,
                    })
                }
                Err(e) => Err(e),
            });
        }
        Ok(out)
    }

    /// One query on a fresh stream.
    pub(crate) async fn query(&self, stmt: Stmt<'_>) -> anyhow::Result<meta::Rows> {
        let sql = stmt.sql.to_string();
        match self.run_fresh(vec![stmt]).await?.into_iter().next() {
            Some(Ok(rows)) => Ok(rows),
            Some(Err(e)) => Err(e.to_db_error(&sql).into()),
            None => anyhow::bail!("empty pipeline response"),
        }
    }
}

/// Resolves when the run or the statement is cancelled.
async fn cancelled(ctx: &ExecContext, own: &CancellationToken) {
    tokio::select! {
        _ = ctx.cancel_token().cancelled() => {}
        _ = own.cancelled() => {}
    }
}

fn cancelled_error() -> anyhow::Error {
    DbError::new("Cancelled").into()
}

/// Hides an `authToken` query parameter.
fn redact_token(url: &str) -> String {
    match url.split_once('?') {
        Some((base, q)) => {
            let q: Vec<String> = q
                .split('&')
                .map(|kv| match kv.split_once('=') {
                    Some((k, _)) if k == "authToken" || k == "auth_token" => format!("{k}=***"),
                    _ => kv.to_string(),
                })
                .collect();
            format!("{base}?{}", q.join("&"))
        }
        None => url.to_string(),
    }
}

#[async_trait]
impl Driver for TursoDriver {
    fn kind(&self) -> DbKind {
        DbKind::Turso
    }

    fn info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Sqlite,
            object_kinds: vec![ObjectKind::Table, ObjectKind::View, ObjectKind::Index, ObjectKind::Trigger],
            edit: !self.read_only,
            transactions: true,
            explain: Some("EXPLAIN QUERY PLAN "),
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
        if (self.read_only || ctx.read_only) && hrana::is_write(sql) {
            return Err(DbError::new("This connection is read-only; the statement was not run.")
                .with_code("READ_ONLY")
                .into());
        }
        let cancel = CancellationToken::new();
        *self.running.lock() = Some(cancel.clone());
        let mut sess = tokio::select! {
            s = self.session.lock() => s,
            _ = cancelled(ctx, &cancel) => return Err(cancelled_error()),
        };
        if !sess.in_tx && sess.last_used.elapsed() > STREAM_REUSE {
            sess.baton = None;
            sess.base_url = None;
        }
        let tx_before = sess.in_tx;
        let res = loop {
            let had_baton = sess.baton.is_some();
            let was_in_tx = sess.in_tx;
            let res = if self.cursor.load(Ordering::Relaxed) {
                self.exec_streaming(&mut sess, sql, ctx, &cancel).await
            } else {
                self.exec_pipeline(&mut sess, sql, ctx, &cancel).await
            };
            // A reused stream that expired outside a transaction: run again on a new one.
            if let Err(e) = &res {
                let gone = e.downcast_ref::<DbError>().is_some_and(|d| {
                    matches!(d.code.as_deref(), Some("STREAM_EXPIRED") | Some("STREAM_CLOSED"))
                        || d.message.contains("invalid baton")
                });
                if gone && had_baton && !was_in_tx && sess.baton.is_none() {
                    continue;
                }
            }
            break res;
        };
        sess.last_used = Instant::now();
        if tx_before && !sess.in_tx && res.is_ok() && !hrana::ends_transaction(sql) {
            // sqld rolls back a transaction that holds the write lock too long while another connection waits.
            ctx.notice("The transaction is no longer open: the server rolled it back (it held the write lock while idle and another connection needed it).");
        }
        self.in_tx.store(sess.in_tx, Ordering::Relaxed);
        self.ensure_keepalive(&sess);
        drop(sess);
        *self.running.lock() = None;
        res
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            anyhow::bail!("This connection is read-only");
        }
        if changes.is_empty() {
            return Ok(0);
        }
        let sqls: Vec<String> = changes.iter().map(|c| Dialect::Sqlite.change_sql(&normalize_change(c))).collect();
        // One transaction on a stream of its own: BEGIN, then each change only if the one before succeeded.
        let mut steps = vec![BatchStep { condition: None, stmt: Stmt::new("BEGIN") }];
        for (i, sql) in sqls.iter().enumerate() {
            steps.push(BatchStep { condition: Some(Condition::Ok { step: i as u32 }), stmt: Stmt::new(sql) });
        }
        let req = PipelineRequest { baton: None, requests: vec![Request::Batch { batch: hrana::Batch { steps } }] };
        let body = match self.client.pipeline(self.proto, None, &req).await? {
            Ok(b) => b,
            Err(f) => return Err(f.into_error("BEGIN")),
        };
        let resp: PipelineResponse<'_> = serde_json::from_slice(&body)?;
        let baton = resp.baton.clone();
        let base_url = resp.base_url.clone();
        let outcome: Result<(), String> = (|| {
            let r = resp.results.into_iter().next().ok_or("empty pipeline response")?;
            let r = r.into_response().map_err(|e| e.message)?;
            let raw = r.result.ok_or("batch response without result")?;
            let br: BatchResult = serde_json::from_str(raw.get()).map_err(|e| e.to_string())?;
            if let Some(Some(e)) = br.step_errors.first() {
                return Err(format!("BEGIN failed: {}", e.message));
            }
            for (i, change) in changes.iter().enumerate() {
                let step = i + 1;
                if let Some(Some(e)) = br.step_errors.get(step) {
                    return Err(format!("Change {} ({}) failed: {}", step, describe(change), e.message));
                }
                let n = match br.step_results.get(step) {
                    Some(Some(s)) => s.affected_row_count,
                    _ => return Err(format!("Change {} ({}) did not run", step, describe(change))),
                };
                if n != 1 {
                    return Err(format!(
                        "Change {} ({}) would affect {} rows instead of 1; nothing was saved",
                        step,
                        describe(change),
                        n
                    ));
                }
            }
            Ok(())
        })();
        let finish = if outcome.is_ok() { "COMMIT" } else { "ROLLBACK" };
        let req = PipelineRequest {
            baton: baton.as_deref(),
            requests: vec![Request::Execute { stmt: Stmt::new(finish) }, Request::Close],
        };
        let end = self.client.pipeline(self.proto, base_url.as_deref(), &req).await;
        match outcome {
            Err(msg) => Err(DbError::new(msg).into()),
            Ok(()) => {
                let body = match end? {
                    Ok(b) => b,
                    Err(f) => return Err(f.into_error("COMMIT")),
                };
                let resp: PipelineResponse<'_> = serde_json::from_slice(&body)?;
                if let Some(r) = resp.results.into_iter().next() {
                    r.into_response().map_err(|e| anyhow::Error::from(e.to_db_error("COMMIT")))?;
                }
                Ok(changes.len() as u64)
            }
        }
    }

    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Relaxed)
    }

    fn cancel(&self) {
        if let Some(t) = self.running.lock().as_ref() {
            t.cancel();
        }
    }

    async fn close(&self) {
        let mut s = self.session.lock().await;
        if let Some(b) = s.baton.take() {
            let req = PipelineRequest { baton: Some(&b), requests: vec![Request::Close] };
            let _ = self.client.pipeline(self.proto, s.base_url.as_deref(), &req).await;
        }
        s.reset();
        self.in_tx.store(false, Ordering::Relaxed);
    }
}

/// `main` is the only schema; drop it so statements use plain names.
fn normalize_change(c: &Change) -> Change {
    let fix = |t: &TableRef| {
        let mut t = t.clone();
        t.catalog = None;
        if t.schema.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("main")) {
            t.schema = None;
        }
        t
    };
    match c {
        Change::Update { table, key, values } => {
            Change::Update { table: fix(table), key: key.clone(), values: values.clone() }
        }
        Change::Insert { table, values } => Change::Insert { table: fix(table), values: values.clone() },
        Change::Delete { table, key } => Change::Delete { table: fix(table), key: key.clone() },
    }
}

fn describe(c: &Change) -> String {
    let verb = match c {
        Change::Update { .. } => "update",
        Change::Insert { .. } => "insert",
        Change::Delete { .. } => "delete",
    };
    format!("{verb} on {}", c.table().display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls() {
        assert_eq!(normalize_url("libsql://db-org.turso.io").unwrap(), ("https://db-org.turso.io".into(), None));
        assert_eq!(normalize_url("https://db-org.turso.io/").unwrap(), ("https://db-org.turso.io".into(), None));
        assert_eq!(normalize_url("http://127.0.0.1:8080").unwrap(), ("http://127.0.0.1:8080".into(), None));
        assert_eq!(normalize_url("ws://localhost:8080").unwrap(), ("http://localhost:8080".into(), None));
        assert_eq!(
            normalize_url("libsql://db.turso.io?authToken=abc").unwrap(),
            ("https://db.turso.io".into(), Some("abc".into()))
        );
        assert_eq!(normalize_url("libsql://localhost:8080?tls=0").unwrap(), ("http://localhost:8080".into(), None));
        assert_eq!(normalize_url("db-org.turso.io").unwrap(), ("https://db-org.turso.io".into(), None));
        assert!(normalize_url("").is_err());
        assert!(normalize_url("postgres://x").is_err());
        assert_eq!(redact_token("libsql://x?authToken=abc&tls=1"), "libsql://x?authToken=***&tls=1");
    }

    #[test]
    fn drops_main_schema() {
        let c = Change::Delete { table: TableRef::new(Some("main"), "t"), key: vec![] };
        assert_eq!(normalize_change(&c).table(), &TableRef::bare("t"));
    }
}
