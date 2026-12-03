//! The JSON-lines client for the Python helper, generic over any byte stream pair (an SSH exec channel, a
//! local child process in tests).
//!
//! One reader task routes each line to the request it answers (every helper message starts with
//! `{"id":<n>,`, so routing does not parse the rest). One writer task sends request lines, so
//! [`AgentClient::cancel`] can be called from synchronous code.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::anyhow;
use parking_lot::Mutex;
use sag_core::DbError;
use serde_json::{Map, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// First line the helper prints, followed by the launch token.
pub const READY_PREFIX: &str = "__SAGITTARION_READY__";

/// Lines buffered per request before the reader waits for the request to catch up.
const PER_REQUEST: usize = 16;
/// Shell noise kept for the error message when the helper never becomes ready.
const NOISE_LIMIT: usize = 4096;

/// Where to find out why the helper died (its stderr, an exit status).
pub type Diagnostics = Arc<dyn Fn() -> String + Send + Sync>;

/// A connection to a running helper.
pub struct AgentClient {
    out: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Vec<u8>>>>>,
    next_id: AtomicU64,
    closed: Arc<Mutex<Option<String>>>,
    in_tx: Arc<AtomicBool>,
    diagnostics: Diagnostics,
}

impl AgentClient {
    /// Starts the reader and writer tasks, writes `preamble` (the helper source, for the bootstrap) and
    /// waits for the ready line carrying `token`.
    pub async fn start<R, W>(
        reader: R,
        writer: W,
        token: &str,
        preamble: Option<Vec<u8>>,
        diagnostics: Diagnostics,
        ready_timeout: Duration,
    ) -> anyhow::Result<Arc<AgentClient>>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (out, out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let closed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Vec<u8>>>>> = Arc::new(Mutex::new(HashMap::new()));
        if let Some(p) = preamble {
            let _ = out.send(p);
        }
        tokio::spawn(write_loop(writer, out_rx, closed.clone()));
        let (ready_tx, ready_rx) = oneshot::channel();
        tokio::spawn(read_loop(reader, token.to_string(), ready_tx, pending.clone(), closed.clone()));
        let client = Arc::new(AgentClient {
            out,
            pending,
            next_id: AtomicU64::new(1),
            closed,
            in_tx: Arc::new(AtomicBool::new(false)),
            diagnostics,
        });
        let res = tokio::time::timeout(ready_timeout, ready_rx).await;
        let noise = match res {
            Ok(Ok(Ok(()))) => return Ok(client),
            Ok(Ok(Err(noise))) => noise,
            Ok(Err(_)) => String::new(),
            Err(_) => {
                client.shutdown();
                anyhow::bail!(
                    "The SQLite helper did not start within {} seconds.{}",
                    ready_timeout.as_secs(),
                    suffix(&(client.diagnostics)())
                );
            }
        };
        // Give the process a moment to report its exit status and stderr.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut msg = String::from("The SQLite helper exited before it was ready.");
        msg.push_str(&suffix(&(client.diagnostics)()));
        let noise = noise.trim();
        if !noise.is_empty() {
            msg.push_str("\nOutput: ");
            msg.push_str(noise);
        }
        anyhow::bail!(msg)
    }

    /// Whether the helper's output has ended.
    pub fn is_closed(&self) -> bool {
        self.closed.lock().is_some()
    }

    /// Whether the main connection was inside a transaction at the last reply.
    pub fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    /// Why the helper is gone, for errors.
    pub fn closed_error(&self) -> anyhow::Error {
        let reason = self.closed.lock().clone().unwrap_or_default();
        let diag = (self.diagnostics)();
        let mut msg = String::from("The SQLite helper on the remote host stopped");
        if !reason.is_empty() && reason != "eof" {
            msg.push_str(&format!(" ({reason})"));
        }
        msg.push('.');
        msg.push_str(&suffix(&diag));
        msg.push_str(" Reconnect to continue.");
        anyhow!(msg)
    }

    /// Sends a request; its messages arrive on the returned handle.
    pub fn begin(self: &Arc<Self>, op: &str, mut body: Map<String, Json>) -> anyhow::Result<Request> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(PER_REQUEST);
        self.pending.lock().insert(id, tx);
        body.insert("id".into(), Json::from(id));
        body.insert("op".into(), Json::from(op));
        let mut line = serde_json::to_vec(&Json::Object(body))?;
        line.push(b'\n');
        let req = Request { id, rx, client: self.clone() };
        if self.out.send(line).is_err() {
            return Err(self.closed_error());
        }
        Ok(req)
    }

    /// Sends a request and waits for its final message, which is returned when `ok`.
    pub async fn call(self: &Arc<Self>, op: &str, body: Map<String, Json>) -> anyhow::Result<Map<String, Json>> {
        let m = self.call_final(op, body).await?;
        self.final_result(m)
    }

    /// Sends a request and returns its final message as it is (`ok` true or false).
    pub async fn call_final(self: &Arc<Self>, op: &str, body: Map<String, Json>) -> anyhow::Result<Map<String, Json>> {
        let mut req = self.begin(op, body)?;
        loop {
            let line = req.next().await?;
            let Some((_, rest)) = split_id(&line) else { continue };
            if let Some(Message::Final(m)) = parse_message(rest)? {
                if let Some(tx) = m.get("tx").and_then(Json::as_bool) {
                    self.in_tx.store(tx, Ordering::Release);
                }
                return Ok(m);
            }
        }
    }

    /// Records the transaction state of a final message and turns `ok: false` into an error.
    pub fn final_result(&self, m: Map<String, Json>) -> anyhow::Result<Map<String, Json>> {
        if let Some(tx) = m.get("tx").and_then(Json::as_bool) {
            self.in_tx.store(tx, Ordering::Release);
        }
        if m.get("ok").and_then(Json::as_bool) == Some(true) {
            return Ok(m);
        }
        Err(error_of(&m))
    }

    /// Asks the helper to interrupt the main lane's statement (`target`: only if it is that request).
    pub fn cancel(&self, target: Option<u64>) {
        let mut m = Map::new();
        m.insert("op".into(), Json::from("cancel"));
        if let Some(t) = target {
            m.insert("target".into(), Json::from(t));
        }
        if let Ok(mut line) = serde_json::to_vec(&Json::Object(m)) {
            line.push(b'\n');
            let _ = self.out.send(line);
        }
    }

    /// Stops routing: pending requests fail; the writer closes the helper's stdin once the client is dropped.
    pub fn shutdown(&self) {
        let mut c = self.closed.lock();
        if c.is_none() {
            *c = Some("closed by the app".into());
        }
        drop(c);
        self.pending.lock().clear();
    }
}

/// The messages of one request.
pub struct Request {
    pub id: u64,
    rx: mpsc::Receiver<Vec<u8>>,
    client: Arc<AgentClient>,
}

impl Request {
    /// The next line for this request (starting `{"id":<id>,`).
    pub async fn next(&mut self) -> anyhow::Result<Vec<u8>> {
        match self.rx.recv().await {
            Some(l) => Ok(l),
            None => Err(self.client.closed_error()),
        }
    }

    pub fn client(&self) -> &Arc<AgentClient> {
        &self.client
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.client.pending.lock().remove(&self.id);
    }
}

fn suffix(diag: &str) -> String {
    let d = diag.trim();
    if d.is_empty() { String::new() } else { format!("\n{d}") }
}

async fn write_loop<W: AsyncWrite + Send + Unpin>(
    mut w: W,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    closed: Arc<Mutex<Option<String>>>,
) {
    while let Some(line) = rx.recv().await {
        let res = async {
            w.write_all(&line).await?;
            w.flush().await
        }
        .await;
        if let Err(e) = res {
            let mut c = closed.lock();
            if c.is_none() {
                *c = Some(format!("could not write to it: {e}"));
            }
            return;
        }
    }
    // Every sender is gone: EOF tells the helper to exit.
    let _ = w.shutdown().await;
}

async fn read_loop<R: AsyncRead + Send + Unpin>(
    r: R,
    token: String,
    ready: oneshot::Sender<Result<(), String>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Vec<u8>>>>>,
    closed: Arc<Mutex<Option<String>>>,
) {
    let mut r = BufReader::with_capacity(256 * 1024, r);
    let mut noise = String::new();
    let mut ready = Some(ready);
    let mut reason = "eof".to_string();
    loop {
        let mut line = Vec::with_capacity(256);
        match r.read_until(b'\n', &mut line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                reason = format!("read failed: {e}");
                break;
            }
        }
        if ready.is_some() {
            let text = String::from_utf8_lossy(&line);
            let t = text.trim();
            if let Some(rest) = t.strip_prefix(READY_PREFIX)
                && rest.trim() == token
            {
                let _ = ready.take().unwrap().send(Ok(()));
            } else if noise.len() < NOISE_LIMIT {
                noise.push_str(t);
                noise.push('\n');
            }
            continue;
        }
        let Some((Some(id), _)) = split_id(&line) else {
            tracing::debug!("sqlite helper: unrouted line {}", String::from_utf8_lossy(&line[..line.len().min(200)]));
            continue;
        };
        let tx = pending.lock().get(&id).cloned();
        if let Some(tx) = tx
            && tx.send(line).await.is_err()
        {
            pending.lock().remove(&id);
        }
    }
    *closed.lock() = Some(reason);
    pending.lock().clear();
    if let Some(r) = ready {
        noise.truncate(NOISE_LIMIT);
        let _ = r.send(Err(noise));
    }
}

/// Splits `{"id":<n>,rest` into the id and `rest` (which starts with the next key, or is `}`).
pub fn split_id(line: &[u8]) -> Option<(Option<u64>, &[u8])> {
    let rest = line.strip_prefix(b"{\"id\":")?;
    let end = rest.iter().position(|b| !(b.is_ascii_digit() || b.is_ascii_alphabetic() || *b == b'-'))?;
    let id = std::str::from_utf8(&rest[..end]).ok()?.parse::<u64>().ok();
    let rest = &rest[end..];
    let rest = rest.strip_prefix(b",").unwrap_or(rest);
    Some((id, rest))
}

/// A helper message, after the id.
#[derive(Debug)]
pub enum Message<'a> {
    /// `rows`: the raw JSON array, written into a result by the caller.
    Rows(&'a [u8]),
    /// `columns`: a result begins.
    Columns(Vec<ColumnHeader>),
    /// `end`: the current result is complete; `more` says rows were left unread.
    End { more: bool },
    /// `done`: a statement without rows: changed rows, its first keyword, milliseconds.
    Done { changes: Option<u64>, verb: String, ms: Option<f64> },
    /// `ok`: the request is finished.
    Final(Map<String, Json>),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct ColumnHeader {
    pub name: String,
    /// The first row's value type: `int`, `real`, `text`, `blob`, or none.
    #[serde(rename = "type")]
    pub value_type: Option<String>,
    /// The declared type, when the column is a column of the table named in the request.
    pub decl: Option<String>,
    /// The column is that table's column of the same name.
    #[serde(default)]
    pub src: bool,
}

/// Parses what follows the id. `Ok(None)` for messages this client does not know.
pub fn parse_message(rest: &[u8]) -> anyhow::Result<Option<Message<'_>>> {
    if let Some(r) = rest.strip_prefix(b"\"rows\":") {
        let end = r.iter().rposition(|b| *b == b'}').ok_or_else(|| anyhow!("malformed rows message"))?;
        return Ok(Some(Message::Rows(&r[..end])));
    }
    let mut obj = Vec::with_capacity(rest.len() + 1);
    obj.push(b'{');
    obj.extend_from_slice(rest);
    let m: Map<String, Json> =
        serde_json::from_slice(&obj).map_err(|e| anyhow!("malformed message from the SQLite helper: {e}"))?;
    if m.contains_key("ok") {
        return Ok(Some(Message::Final(m)));
    }
    if let Some(c) = m.get("columns") {
        return Ok(Some(Message::Columns(serde_json::from_value(c.clone())?)));
    }
    if let Some(e) = m.get("end") {
        return Ok(Some(Message::End { more: e.get("more").and_then(Json::as_bool).unwrap_or(false) }));
    }
    if let Some(d) = m.get("done") {
        return Ok(Some(Message::Done {
            changes: d.get("changes").and_then(Json::as_u64),
            verb: d.get("verb").and_then(Json::as_str).unwrap_or("").to_string(),
            ms: d.get("ms").and_then(Json::as_f64),
        }));
    }
    Ok(None)
}

/// The error of a final message with `ok: false`: SQLite's own errors become [`DbError`]s.
pub fn error_of(m: &Map<String, Json>) -> anyhow::Error {
    let msg = m.get("error").and_then(Json::as_str).unwrap_or("The SQLite helper reported an error").to_string();
    if let Some(trace) = m.get("trace").and_then(Json::as_str) {
        tracing::warn!("sqlite helper failure: {trace}");
    }
    if m.get("sqlite").and_then(Json::as_bool) == Some(true) {
        let mut e = DbError::new(msg);
        if let Some(c) = m.get("code").and_then(Json::as_str) {
            e = e.with_code(c);
        }
        return e.into();
    }
    anyhow!(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_messages() {
        let (id, rest) = split_id(b"{\"id\":42,\"rows\":[[1,\"a\"]]}\n").unwrap();
        assert_eq!(id, Some(42));
        match parse_message(rest).unwrap() {
            Some(Message::Rows(r)) => assert_eq!(r, b"[[1,\"a\"]]"),
            other => panic!("{other:?}"),
        }
        let (id, rest) = split_id(b"{\"id\":7}").unwrap();
        assert_eq!(id, Some(7));
        assert!(parse_message(rest).unwrap().is_none());
        let (id, _) = split_id(b"{\"id\":null,\"ok\":false,\"error\":\"x\"}").unwrap();
        assert_eq!(id, None);
        assert!(split_id(b"noise").is_none());

        let (_, rest) = split_id(b"{\"id\":3,\"columns\":[{\"name\":\"a\",\"type\":\"int\"},{\"name\":\"b\",\"type\":null,\"decl\":\"TEXT\",\"src\":true}]}").unwrap();
        match parse_message(rest).unwrap() {
            Some(Message::Columns(c)) => {
                assert_eq!(
                    c[0],
                    ColumnHeader { name: "a".into(), value_type: Some("int".into()), decl: None, src: false }
                );
                assert_eq!(c[1].decl.as_deref(), Some("TEXT"));
                assert!(c[1].src);
            }
            other => panic!("{other:?}"),
        }
        let (_, rest) = split_id(b"{\"id\":3,\"end\":{\"more\":true,\"rows\":10}}").unwrap();
        assert!(matches!(parse_message(rest).unwrap(), Some(Message::End { more: true })));
        let (_, rest) = split_id(b"{\"id\":3,\"done\":{\"changes\":2,\"verb\":\"UPDATE\",\"ms\":0.1}}").unwrap();
        match parse_message(rest).unwrap() {
            Some(Message::Done { changes: Some(2), verb, ms: Some(_) }) => assert_eq!(verb, "UPDATE"),
            other => panic!("{other:?}"),
        }
        let (_, rest) = split_id(b"{\"id\":3,\"ok\":false,\"error\":\"no such table: x\",\"sqlite\":true,\"code\":\"SQLITE_ERROR\",\"tx\":true}").unwrap();
        let Some(Message::Final(m)) = parse_message(rest).unwrap() else { panic!() };
        let e = error_of(&m);
        let db = e.downcast_ref::<DbError>().unwrap();
        assert_eq!(db.message, "no such table: x");
        assert_eq!(db.code.as_deref(), Some("SQLITE_ERROR"));
    }

    /// The client against a scripted peer: routing, interleaved requests, cancel lines, EOF.
    #[tokio::test]
    async fn framing_over_a_duplex() {
        let (client_side, helper_side) = tokio::io::duplex(1 << 16);
        let (cr, cw) = tokio::io::split(client_side);
        let (hr, mut hw) = tokio::io::split(helper_side);
        let helper = tokio::spawn(async move {
            let mut lines = BufReader::new(hr).lines();
            // The preamble arrives first.
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "PREAMBLE");
            hw.write_all(b"motd noise\n__SAGITTARION_READY__ tok\n").await.unwrap();
            let a = lines.next_line().await.unwrap().unwrap();
            let b = lines.next_line().await.unwrap().unwrap();
            let a: Json = serde_json::from_str(&a).unwrap();
            let b: Json = serde_json::from_str(&b).unwrap();
            let (ia, ib) = (a["id"].as_u64().unwrap(), b["id"].as_u64().unwrap());
            // Answer out of order, with a stray line in between.
            hw.write_all(format!("{{\"id\":{ib},\"ok\":true,\"v\":\"b\",\"tx\":true}}\n").as_bytes()).await.unwrap();
            hw.write_all(b"{\"id\":999,\"ok\":true}\n").await.unwrap();
            hw.write_all(format!("{{\"id\":{ia},\"ok\":false,\"error\":\"boom\",\"tx\":false}}\n").as_bytes())
                .await
                .unwrap();
            let c = lines.next_line().await.unwrap().unwrap();
            assert!(c.contains("\"cancel\"") && c.contains("\"target\":5"), "{c}");
            // Then the helper dies.
        });
        let client = AgentClient::start(
            cr,
            cw,
            "tok",
            Some(b"PREAMBLE\n".to_vec()),
            Arc::new(|| "stderr tail".into()),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let c2 = client.clone();
        let fa = tokio::spawn(async move { c2.call("a", Map::new()).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let rb = client.call("b", Map::new()).await.unwrap();
        assert_eq!(rb["v"], "b");
        let ea = fa.await.unwrap().unwrap_err();
        assert_eq!(ea.to_string(), "boom");
        client.cancel(Some(5));
        helper.await.unwrap();
        // EOF: later calls fail with the diagnostics.
        for _ in 0..50 {
            if client.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let e = client.call("c", Map::new()).await.unwrap_err().to_string();
        assert!(e.contains("stopped") && e.contains("stderr tail"), "{e}");
    }

    #[tokio::test]
    async fn not_ready() {
        let (client_side, helper_side) = tokio::io::duplex(1024);
        let (cr, cw) = tokio::io::split(client_side);
        tokio::spawn(async move {
            let (hr, mut hw) = tokio::io::split(helper_side);
            hw.write_all(b"python3: command not found\n").await.unwrap();
            drop((hr, hw));
        });
        let e = AgentClient::start(cr, cw, "tok", None, Arc::new(|| "Exit code 127.".into()), Duration::from_secs(5))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            e.contains("exited before it was ready") && e.contains("Exit code 127") && e.contains("command not found"),
            "{e}"
        );
    }
}
