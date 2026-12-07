//! One PostgreSQL connection speaking the wire protocol directly.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskCx, Poll, Waker};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail};
use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::{ChannelBinding, SCRAM_SHA_256, ScramSha256};
use postgres_protocol::message::backend::{ErrorFields, Message};
use postgres_protocol::message::frontend;
use sag_core::{DbError, SslMode, TlsConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// What it takes to open a connection.
#[derive(Clone)]
pub struct ConnOpts {
    pub host: String,
    pub port: u16,
    pub tls_host: String,
    pub user: String,
    pub password: Option<String>,
    pub database: String,
    pub tls: TlsConfig,
    pub key_passphrase: Option<String>,
    pub read_only: bool,
    pub application_name: String,
}

pub enum Stream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut TaskCx<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut TaskCx<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskCx<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskCx<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

pub struct PgConn {
    io: Stream,
    rbuf: BytesMut,
    pub wbuf: BytesMut,
    pub params: HashMap<String, String>,
    pub key: Option<(i32, i32)>,
    /// `I` idle, `T` in a transaction, `E` in a failed transaction.
    pub tx_status: u8,
    pub tls: bool,
    /// A read or write failed, or the server closed the connection: it cannot be used again.
    pub broken: bool,
    /// A request went out and its answer has not been read up to ReadyForQuery yet. Still set when the next
    /// request is due, the connection is out of step: whoever sent the request gave up reading.
    pub busy: bool,
    /// When the last answer finished. Wall-clock time, so that time asleep counts.
    last_used: SystemTime,
    /// What statements left in the session that later ones may depend on (settings, temporary tables), by
    /// name: a new connection does not have it.
    pub session: BTreeSet<String>,
}

/// How long a connection may sit unused before it is pinged before use: a connection that died while the
/// computer slept, or that a NAT router forgot, looks alive until something is sent on it.
pub const IDLE_CHECK: Duration = Duration::from_secs(30);
const PING_TIMEOUT: Duration = Duration::from_secs(5);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Opens a TCP connection and negotiates TLS per the mode. Returns the stream and whether it is encrypted.
pub async fn open_stream(opts: &ConnOpts, mode: SslMode) -> anyhow::Result<Stream> {
    let addr = format!("{}:{}", opts.host, opts.port);
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| anyhow::anyhow!("Timed out connecting to {addr}"))?
        .with_context(|| format!("Could not connect to {addr}"))?;
    let _ = tcp.set_nodelay(true);
    if mode == SslMode::Disable {
        return Ok(Stream::Plain(tcp));
    }
    let mut tcp = tcp;
    let mut buf = BytesMut::new();
    frontend::ssl_request(&mut buf);
    tcp.write_all(&buf).await?;
    let mut answer = [0u8; 1];
    tcp.read_exact(&mut answer).await.context("The server closed the connection during the SSL request")?;
    match answer[0] {
        b'S' => {
            let cfg =
                crate::tls::client_config(&TlsConfig { mode, ..opts.tls.clone() }, opts.key_passphrase.as_deref())?;
            let connector = tokio_rustls::TlsConnector::from(cfg);
            let name = crate::tls::server_name(&opts.tls_host)?;
            let tls = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
                .await
                .map_err(|_| anyhow::anyhow!("Timed out during the TLS handshake"))?
                .context("TLS handshake failed")?;
            Ok(Stream::Tls(Box::new(tls)))
        }
        b'N' => {
            if mode == SslMode::Prefer {
                Ok(Stream::Plain(tcp))
            } else {
                bail!("The server does not support SSL, but SSL mode \"{}\" requires it", mode.label())
            }
        }
        other => bail!("Unexpected answer to the SSL request: {:?}", other as char),
    }
}

impl PgConn {
    pub async fn connect(opts: &ConnOpts) -> anyhow::Result<PgConn> {
        let mode = opts.tls.mode;
        let io = match open_stream(opts, mode).await {
            Ok(s) => s,
            // libpq's `prefer`: when the TLS handshake itself fails, try again without.
            Err(e) if mode == SslMode::Prefer && format!("{e:#}").contains("TLS") => {
                open_stream(opts, SslMode::Disable).await.map_err(|_| e)?
            }
            Err(e) => return Err(e),
        };
        let tls = matches!(io, Stream::Tls(_));
        let mut conn = PgConn {
            io,
            rbuf: BytesMut::with_capacity(256 * 1024),
            wbuf: BytesMut::with_capacity(8 * 1024),
            params: HashMap::new(),
            key: None,
            tx_status: b'I',
            tls,
            broken: false,
            busy: false,
            last_used: SystemTime::now(),
            session: BTreeSet::new(),
        };
        conn.startup(opts).await?;
        Ok(conn)
    }

    async fn startup(&mut self, opts: &ConnOpts) -> anyhow::Result<()> {
        let mut params: Vec<(&str, &str)> = vec![
            ("user", opts.user.as_str()),
            ("client_encoding", "UTF8"),
            ("application_name", opts.application_name.as_str()),
        ];
        if !opts.database.is_empty() {
            params.push(("database", opts.database.as_str()));
        }
        if opts.read_only {
            params.push(("options", "-c default_transaction_read_only=on"));
        }
        frontend::startup_message(params.iter().copied(), &mut self.wbuf)?;
        self.flush().await?;

        let mut scram: Option<ScramSha256> = None;
        loop {
            match self.read().await? {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword => {
                    let pw = self.password(opts)?;
                    frontend::password_message(pw.as_bytes(), &mut self.wbuf)?;
                    self.flush().await?;
                }
                Message::AuthenticationMd5Password(body) => {
                    let pw = self.password(opts)?;
                    let hash =
                        postgres_protocol::authentication::md5_hash(opts.user.as_bytes(), pw.as_bytes(), body.salt());
                    frontend::password_message(hash.as_bytes(), &mut self.wbuf)?;
                    self.flush().await?;
                }
                Message::AuthenticationSasl(body) => {
                    let mut mechs = body.mechanisms();
                    let mut has_scram = false;
                    while let Some(m) = mechs.next()? {
                        if m == SCRAM_SHA_256 {
                            has_scram = true;
                        }
                    }
                    if !has_scram {
                        bail!(
                            "The server asks for an authentication method Sagittarion does not support (SCRAM-SHA-256-PLUS only)"
                        );
                    }
                    let pw = self.password(opts)?;
                    let s = ScramSha256::new(pw.as_bytes(), ChannelBinding::unsupported());
                    frontend::sasl_initial_response(SCRAM_SHA_256, s.message(), &mut self.wbuf)?;
                    self.flush().await?;
                    scram = Some(s);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let s = scram.as_mut().context("Unexpected SASL message")?;
                    s.update(body.data()).context("SCRAM authentication failed")?;
                    frontend::sasl_response(s.message(), &mut self.wbuf)?;
                    self.flush().await?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    let s = scram.as_mut().context("Unexpected SASL message")?;
                    s.finish(body.data()).context("The server's SCRAM signature did not verify")?;
                }
                Message::AuthenticationGss | Message::AuthenticationSspi | Message::AuthenticationKerberosV5 => {
                    bail!("The server asks for GSSAPI/SSPI authentication, which Sagittarion does not support");
                }
                Message::BackendKeyData(k) => self.key = Some((k.process_id(), k.secret_key())),
                Message::ParameterStatus(p) => {
                    self.params.insert(p.name()?.to_string(), p.value()?.to_string());
                }
                Message::NoticeResponse(_) => {}
                Message::ErrorResponse(e) => return Err(error_from_fields(e.fields()).into()),
                Message::ReadyForQuery(r) => {
                    self.tx_status = r.status();
                    return Ok(());
                }
                _ => bail!("Unexpected message during startup"),
            }
        }
    }

    fn password(&self, opts: &ConnOpts) -> anyhow::Result<String> {
        opts.password.clone().filter(|p| !p.is_empty()).ok_or_else(|| {
            anyhow::Error::new(
                DbError::new(format!("The server asks for a password for user \"{}\"", opts.user)).with_code("28P01"),
            )
        })
    }

    /// Sends what is in the write buffer. On failure the buffer keeps the request, which did not (fully) reach
    /// the server, and the connection is broken.
    pub async fn flush(&mut self) -> io::Result<()> {
        if !self.wbuf.is_empty() {
            self.busy = true;
            if let Err(e) = self.io.write_all(&self.wbuf).await {
                self.broken = true;
                return Err(e);
            }
            self.wbuf.clear();
        }
        self.io.flush().await.inspect_err(|_| self.broken = true)
    }

    /// Reads the next message.
    #[inline]
    pub async fn read(&mut self) -> anyhow::Result<Message> {
        loop {
            match Message::parse(&mut self.rbuf) {
                Ok(Some(m)) => {
                    if matches!(m, Message::ReadyForQuery(_)) {
                        self.busy = false;
                        self.last_used = SystemTime::now();
                    }
                    return Ok(m);
                }
                Ok(None) => {}
                Err(e) => {
                    self.broken = true;
                    return Err(e.into());
                }
            }
            if self.rbuf.capacity() - self.rbuf.len() < 64 * 1024 {
                self.rbuf.reserve(256 * 1024);
            }
            match self.io.read_buf(&mut self.rbuf).await {
                Ok(0) => {
                    self.broken = true;
                    bail!("The server closed the connection");
                }
                Ok(_) => {}
                Err(e) => {
                    self.broken = true;
                    return Err(e.into());
                }
            }
        }
    }

    /// How long the connection has been unused.
    pub fn idle_for(&self) -> Duration {
        SystemTime::now().duration_since(self.last_used).unwrap_or_default()
    }

    /// Whether an idle connection is still there, as far as can be told without waiting: reads whatever the
    /// server sent since its last answer. The server closing it (end of stream, or a FATAL error sent first, as
    /// when an administrator, an idle timeout or a restart ends the session), a reset, or anything that is not
    /// a notice means it cannot be used.
    pub fn alive_now(&mut self) -> bool {
        if self.broken || self.busy {
            return false;
        }
        let mut cx = TaskCx::from_waker(Waker::noop());
        loop {
            loop {
                match Message::parse(&mut self.rbuf) {
                    Ok(None) => break,
                    Ok(Some(Message::ParameterStatus(p))) => {
                        if let (Ok(k), Ok(v)) = (p.name(), p.value()) {
                            self.params.insert(k.to_string(), v.to_string());
                        }
                    }
                    Ok(Some(Message::NoticeResponse(_) | Message::NotificationResponse(_))) => {}
                    Ok(Some(_)) | Err(_) => {
                        self.broken = true;
                        return false;
                    }
                }
            }
            let mut chunk = [0u8; 4096];
            let mut buf = ReadBuf::new(&mut chunk);
            match Pin::new(&mut self.io).poll_read(&mut cx, &mut buf) {
                Poll::Pending => return true,
                Poll::Ready(Ok(())) => {
                    if buf.filled().is_empty() {
                        self.broken = true;
                        return false;
                    }
                    self.rbuf.extend_from_slice(buf.filled());
                }
                Poll::Ready(Err(_)) => {
                    self.broken = true;
                    return false;
                }
            }
        }
    }

    /// Sends an empty query and waits briefly for the answer. False (and broken) when none comes.
    pub async fn ping(&mut self) -> bool {
        let round_trip = async {
            frontend::query("", &mut self.wbuf).ok()?;
            self.flush().await.ok()?;
            loop {
                match self.read().await.ok()? {
                    Message::ReadyForQuery(r) => {
                        self.tx_status = r.status();
                        return Some(());
                    }
                    Message::ParameterStatus(p) => {
                        if let (Ok(k), Ok(v)) = (p.name(), p.value()) {
                            self.params.insert(k.to_string(), v.to_string());
                        }
                    }
                    _ => {}
                }
            }
        };
        let ok = matches!(tokio::time::timeout(PING_TIMEOUT, round_trip).await, Ok(Some(())));
        if !ok {
            self.broken = true;
        }
        ok
    }

    /// Reads past the rest of an answer that was left unread, up to its ReadyForQuery, giving up (broken)
    /// after `timeout`.
    pub async fn drain(&mut self, timeout: Duration) -> bool {
        let rest = async {
            loop {
                if let Message::ReadyForQuery(r) = self.read().await? {
                    self.tx_status = r.status();
                    return anyhow::Ok(());
                }
            }
        };
        let ok = matches!(tokio::time::timeout(timeout, rest).await, Ok(Ok(())));
        if !ok {
            self.broken = true;
        }
        ok
    }

    /// Whether the connection can take the next request: [`alive_now`](Self::alive_now), and after a pause of
    /// [`IDLE_CHECK`] it also answers a ping.
    pub async fn healthy(&mut self) -> bool {
        self.alive_now() && (self.idle_for() < IDLE_CHECK || self.ping().await)
    }

    /// Runs a simple query and returns every row of every result as text. For metadata.
    pub async fn simple(&mut self, sql: &str) -> anyhow::Result<Vec<Vec<Option<String>>>> {
        frontend::query(sql, &mut self.wbuf)?;
        self.flush().await?;
        let mut rows = Vec::new();
        let mut err = None;
        loop {
            match self.read().await? {
                Message::DataRow(row) => {
                    let buf = row.buffer();
                    let mut out = Vec::new();
                    let mut ranges = row.ranges();
                    while let Some(r) = ranges.next()? {
                        out.push(r.map(|r| String::from_utf8_lossy(&buf[r]).into_owned()));
                    }
                    rows.push(out);
                }
                Message::ErrorResponse(e) => err = Some(error_from_fields(e.fields())),
                Message::ReadyForQuery(r) => {
                    self.tx_status = r.status();
                    break;
                }
                Message::ParameterStatus(p) => {
                    self.params.insert(p.name()?.to_string(), p.value()?.to_string());
                }
                _ => {}
            }
        }
        match err {
            Some(e) => Err(e.into()),
            None => Ok(rows),
        }
    }

    /// Runs a simple query that returns nothing of interest; returns the last command tag.
    pub async fn command(&mut self, sql: &str) -> anyhow::Result<String> {
        frontend::query(sql, &mut self.wbuf)?;
        self.flush().await?;
        let mut tag = String::new();
        let mut err = None;
        loop {
            match self.read().await? {
                Message::CommandComplete(c) => tag = c.tag()?.to_string(),
                Message::ErrorResponse(e) => err = Some(error_from_fields(e.fields())),
                Message::ReadyForQuery(r) => {
                    self.tx_status = r.status();
                    break;
                }
                _ => {}
            }
        }
        match err {
            Some(e) => Err(e.into()),
            None => Ok(tag),
        }
    }

    pub async fn terminate(&mut self) {
        frontend::terminate(&mut self.wbuf);
        let _ = self.flush().await;
        let _ = self.io.shutdown().await;
    }
}

/// Asks the server to cancel what the connection with this key is running.
pub async fn send_cancel(opts: Arc<ConnOpts>, key: (i32, i32), tls: bool) -> anyhow::Result<()> {
    let mode = if tls { SslMode::Require } else { SslMode::Disable };
    let mut opts2 = (*opts).clone();
    // The cancel connection only needs encryption, not the client certificate's identity... but servers that
    // require client certificates check it at the TLS layer, so keep the configured certificate.
    opts2.tls.mode = mode;
    let mut stream = match open_stream(&opts2, mode).await {
        Ok(s) => s,
        Err(_) => open_stream(&opts2, SslMode::Disable).await?,
    };
    let mut buf = BytesMut::new();
    frontend::cancel_request(key.0, key.1, &mut buf);
    stream.write_all(&buf).await?;
    stream.flush().await?;
    // The server closes the connection when done.
    let mut sink = [0u8; 16];
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut sink)).await;
    Ok(())
}

pub fn error_from_fields(mut fields: ErrorFields<'_>) -> DbError {
    let mut e = DbError::default();
    let mut severity = String::new();
    while let Ok(Some(f)) = fields.next() {
        let v = String::from_utf8_lossy(f.value_bytes()).into_owned();
        match f.type_() {
            b'V' | b'S' if severity.is_empty() => severity = v,
            b'C' => e.code = Some(v),
            b'M' => e.message = v,
            b'D' => e.detail = Some(v),
            b'H' => e.hint = Some(v),
            b'P' => e.position = v.parse().ok(),
            _ => {}
        }
    }
    if e.message.is_empty() {
        e.message = "Unknown server error".into();
    }
    if !severity.is_empty() && severity != "ERROR" {
        e.message = format!("{severity}: {}", e.message);
    }
    e
}

/// The notice text for the run's message list: `NOTICE: message`.
pub fn notice_text(mut fields: ErrorFields<'_>) -> String {
    let mut sev = String::from("NOTICE");
    let mut msg = String::new();
    while let Ok(Some(f)) = fields.next() {
        match f.type_() {
            b'V' => sev = String::from_utf8_lossy(f.value_bytes()).into_owned(),
            b'S' if sev == "NOTICE" => sev = String::from_utf8_lossy(f.value_bytes()).into_owned(),
            b'M' => msg = String::from_utf8_lossy(f.value_bytes()).into_owned(),
            _ => {}
        }
    }
    format!("{sev}: {msg}")
}

/// Quotes a string literal for a simple query (standard_conforming_strings is on since 9.1).
pub fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
