//! The SQL REST API v2: submitting statements, waiting for asynchronous ones, fetching result partitions and
//! cancelling.
//!
//! Every request is independent (the API keeps no session between statements), so the driver can run
//! metadata requests while a query streams without a second connection.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use reqwest::{Method, RequestBuilder, StatusCode};
use sag_core::{CancellationToken, DbError};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::auth::Auth;
use crate::convert::RowType;

const STATEMENTS: &str = "/api/v2/statements";
/// Attempts for a request that fails with a network error, 429 or 5xx.
const MAX_ATTEMPTS: u32 = 4;

/// The context a statement runs in. The API is stateless: these travel with every request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub warehouse: Option<String>,
    pub role: Option<String>,
}

/// Per-connection request settings.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// Statement timeout in seconds; `None` leaves the account's `STATEMENT_TIMEOUT_IN_SECONDS`.
    pub timeout: Option<u64>,
    /// Session parameters sent with each statement.
    pub parameters: BTreeMap<String, String>,
}

impl Settings {
    pub fn new() -> Self {
        let mut parameters = BTreeMap::new();
        parameters.insert("MULTI_STATEMENT_COUNT".into(), "1".into());
        parameters.insert("BINARY_OUTPUT_FORMAT".into(), "HEX".into());
        parameters.insert("QUERY_TAG".into(), "sagittarion".into());
        Settings { timeout: None, parameters }
    }
}

#[derive(Serialize)]
struct Body<'a> {
    statement: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warehouse: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a str>,
    parameters: &'a BTreeMap<String, String>,
}

/// `QueryStatus` / `QueryFailureStatus`: 202, 422 and error bodies.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub code: Option<String>,
    pub message: Option<String>,
    pub sql_state: Option<String>,
    pub statement_handle: Option<String>,
    pub statement_status_url: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ResultSetMetaData {
    pub num_rows: Option<u64>,
    /// One entry per partition; only the count matters here.
    #[serde(default)]
    pub partition_info: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    pub row_type: Vec<RowType>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub num_rows_inserted: Option<u64>,
    pub num_rows_updated: Option<u64>,
    pub num_rows_deleted: Option<u64>,
}

impl Stats {
    pub fn affected(&self) -> Option<u64> {
        let parts = [self.num_rows_inserted, self.num_rows_updated, self.num_rows_deleted];
        if parts.iter().all(Option::is_none) { None } else { Some(parts.iter().flatten().sum()) }
    }
}

/// A finished statement (`ResultSet`). `data` is the first partition, kept raw to stream it into storage.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultSet<'a> {
    pub result_set_meta_data: Option<ResultSetMetaData>,
    #[serde(borrow, default)]
    pub data: Option<&'a RawValue>,
    pub statement_handle: Option<String>,
    pub message: Option<String>,
    pub stats: Option<Stats>,
}

pub struct Api {
    http: reqwest::Client,
    base: String,
    auth: Auth,
}

/// What a submitted statement came to.
pub enum Submitted {
    /// The `ResultSet` body.
    Done(Bytes),
    /// The run was cancelled; the server was asked to stop.
    Cancelled,
}

impl Api {
    pub fn new(base: String, auth: Auth) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("Sagittarion/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .context("cannot create the HTTP client")?;
        Ok(Api { http, base, auth })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    fn request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        let (authz, kind) = self.auth.header();
        self.http
            .request(method, format!("{}{}", self.base, path_and_query))
            .header("Authorization", authz)
            .header("X-Snowflake-Authorization-Token-Type", kind)
            .header("Accept", "application/json")
    }

    /// Sends a request built by `make(attempt)`, retrying network failures, 429 and 5xx with backoff.
    async fn send(&self, make: impl Fn(u32) -> RequestBuilder) -> anyhow::Result<(StatusCode, Bytes)> {
        let mut attempt = 0;
        loop {
            let last = attempt + 1 >= MAX_ATTEMPTS;
            match make(attempt).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let retryable =
                        status == StatusCode::TOO_MANY_REQUESTS || matches!(status.as_u16(), 500 | 502 | 503 | 504);
                    if retryable && !last {
                        tracing::debug!(%status, attempt, "Snowflake request will be retried");
                    } else {
                        match resp.bytes().await {
                            Ok(b) => return Ok((status, b)),
                            Err(e) if last => return Err(anyhow::Error::new(e).context("reading Snowflake's response")),
                            Err(_) => {}
                        }
                    }
                }
                Err(e) if last || !(e.is_connect() || e.is_timeout() || e.is_request() || e.is_body()) => {
                    return Err(anyhow::Error::new(e).context(format!("cannot reach Snowflake at {}", self.base)));
                }
                Err(_) => {}
            }
            tokio::time::sleep(backoff(attempt)).await;
            attempt += 1;
        }
    }

    fn body(sql: &str, session: &Session, settings: &Settings) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Body {
            statement: sql,
            timeout: settings.timeout,
            database: session.database.as_deref(),
            schema: session.schema.as_deref(),
            warehouse: session.warehouse.as_deref(),
            role: session.role.as_deref(),
            parameters: &settings.parameters,
        })?)
    }

    async fn post_statement(
        &self,
        request_id: &str,
        body: &[u8],
        asynchronous: bool,
    ) -> anyhow::Result<(StatusCode, Bytes)> {
        self.send(|attempt| {
            let mut q = format!("{STATEMENTS}?requestId={request_id}");
            if attempt > 0 || asynchronous {
                // Resubmitting with the same request id returns the statement already running.
                q.push_str("&retry=true");
            }
            if asynchronous {
                q.push_str("&async=true");
            }
            self.request(Method::POST, &q).header("Content-Type", "application/json").body(body.to_vec())
        })
        .await
    }

    /// Runs `sql` to completion. Waits for asynchronous execution (202) by polling, and stops (asking the
    /// server to cancel) when `cancel` fires. `on_handle` learns the statement handle as soon as it is known.
    pub async fn run(
        self: &Arc<Self>,
        sql: &str,
        session: &Session,
        settings: &Settings,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Submitted> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let body = Self::body(sql, session, settings)?;
        let first = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // The statement may already be running: look its handle up by request id and cancel it.
                let (api, rid, b) = (self.clone(), request_id.clone(), body.clone());
                tokio::spawn(async move { api.cancel_request(&rid, &b).await });
                return Ok(Submitted::Cancelled);
            }
            r = self.post_statement(&request_id, &body, false) => r?,
        };
        let (mut status, mut bytes) = first;
        let mut delay = Duration::from_millis(50);
        loop {
            match status {
                StatusCode::OK => return Ok(Submitted::Done(bytes)),
                StatusCode::ACCEPTED => {
                    let st: Status = serde_json::from_slice(&bytes).unwrap_or_default();
                    let handle =
                        st.statement_handle.clone().context("Snowflake accepted the statement without a handle")?;
                    let url = st.statement_status_url.clone().unwrap_or_else(|| format!("{STATEMENTS}/{handle}"));
                    let poll = async {
                        tokio::time::sleep(delay).await;
                        self.send(|_| self.request(Method::GET, &url)).await
                    };
                    let r = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let (api, h) = (self.clone(), handle.clone());
                            tokio::spawn(async move { api.cancel_handle(&h).await });
                            return Ok(Submitted::Cancelled);
                        }
                        r = poll => r?,
                    };
                    (status, bytes) = r;
                    delay = (delay * 2).min(Duration::from_secs(1));
                }
                _ => return Err(api_error(status, &bytes, sql)),
            }
        }
    }

    /// One result partition (`partition` ≥ 1), decompressed.
    pub async fn partition(&self, handle: &str, partition: usize) -> anyhow::Result<Bytes> {
        let q = format!("{STATEMENTS}/{handle}?partition={partition}");
        let (status, bytes) = self.send(|_| self.request(Method::GET, &q)).await?;
        if status != StatusCode::OK {
            return Err(api_error(status, &bytes, ""));
        }
        // Normally decompressed by the client (`Content-Encoding: gzip`); a gzip body without the header too.
        if bytes.starts_with(&[0x1f, 0x8b]) {
            let mut out = Vec::with_capacity(bytes.len() * 4);
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut out)
                .context("cannot decompress a result partition")?;
            return Ok(Bytes::from(out));
        }
        Ok(bytes)
    }

    /// Asks the server to stop a statement. Best effort.
    pub async fn cancel_handle(&self, handle: &str) {
        let q = format!("{STATEMENTS}/{handle}/cancel");
        match self.send(|_| self.request(Method::POST, &q)).await {
            Ok((s, _)) if s.is_success() => tracing::debug!(handle, "Snowflake statement cancelled"),
            Ok((s, b)) => tracing::warn!(handle, %s, body = %String::from_utf8_lossy(&b), "cancel refused"),
            Err(e) => tracing::warn!(handle, "cancel failed: {e:#}"),
        }
    }

    /// Cancels a statement whose submission was abandoned before its handle came back.
    async fn cancel_request(&self, request_id: &str, body: &[u8]) {
        let lookup = tokio::time::timeout(Duration::from_secs(15), self.post_statement(request_id, body, true)).await;
        let Ok(Ok((status, bytes))) = lookup else { return };
        if status == StatusCode::ACCEPTED
            && let Ok(st) = serde_json::from_slice::<Status>(&bytes)
            && let Some(h) = st.statement_handle
        {
            self.cancel_handle(&h).await;
        }
    }
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(match attempt {
        0 => 250,
        1 => 1000,
        _ => 3000,
    })
}

/// A Snowflake error body as a [`DbError`].
pub fn api_error(status: StatusCode, body: &[u8], sql: &str) -> anyhow::Error {
    let st: Status = serde_json::from_slice(body).unwrap_or_default();
    let message = st.message.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| {
        let text = String::from_utf8_lossy(body).trim().to_string();
        if text.is_empty() { format!("Snowflake returned HTTP {status}") } else { text }
    });
    let message = match status.as_u16() {
        401 => format!("Authentication failed: {message}"),
        403 => format!("Not allowed: {message}"),
        408 => format!("The statement timed out: {message}"),
        _ => message,
    };
    let mut e = DbError::new(message);
    e.position = crate::sql::error_position(&e.message, sql);
    e.code = st.code;
    e.detail = st.sql_state.map(|s| format!("SQL state {s}"));
    anyhow::Error::new(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_become_db_errors() {
        let body = br#"{"code":"002003","sqlState":"02000","message":"SQL compilation error:\nsyntax error line 1 at position 9 unexpected 'form'.","statementHandle":"h"}"#;
        let e = api_error(StatusCode::UNPROCESSABLE_ENTITY, body, "select * form t");
        let d = e.downcast_ref::<DbError>().unwrap();
        assert_eq!(d.code.as_deref(), Some("002003"));
        assert_eq!(d.detail.as_deref(), Some("SQL state 02000"));
        assert_eq!(d.position, Some(10));
        assert!(d.message.starts_with("SQL compilation error"));

        let e = api_error(StatusCode::UNAUTHORIZED, br#"{"code":"390303","message":"Invalid token"}"#, "");
        assert_eq!(e.downcast_ref::<DbError>().unwrap().message, "Authentication failed: Invalid token");
        let e = api_error(StatusCode::BAD_GATEWAY, b"", "");
        assert!(e.to_string().contains("502"));
    }

    #[test]
    fn body_shape() {
        let s = Session { database: Some("DB".into()), schema: None, warehouse: Some("WH".into()), role: None };
        let mut st = Settings::new();
        st.timeout = Some(60);
        let v: serde_json::Value = serde_json::from_slice(&Api::body("select 1", &s, &st).unwrap()).unwrap();
        assert_eq!(v["statement"], "select 1");
        assert_eq!(v["database"], "DB");
        assert_eq!(v["warehouse"], "WH");
        assert_eq!(v["timeout"], 60);
        assert!(v.get("schema").is_none());
        assert_eq!(v["parameters"]["MULTI_STATEMENT_COUNT"], "1");
        assert_eq!(v["parameters"]["BINARY_OUTPUT_FORMAT"], "HEX");
    }

    #[test]
    fn stats() {
        let s: Stats = serde_json::from_str(r#"{"numRowsInserted":2,"numRowsUpdated":3}"#).unwrap();
        assert_eq!(s.affected(), Some(5));
        assert_eq!(Stats::default().affected(), None);
    }
}
