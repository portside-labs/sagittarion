//! Remote commands: an exec channel as stdin (`AsyncWrite`), stdout (`AsyncRead`), stderr text and an exit
//! status.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use russh::{ChannelMsg, ChannelReadHalf};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::watch;

/// How much stderr is kept (the tail), for diagnostics.
const STDERR_TAIL: usize = 64 * 1024;
/// Stdout buffered between the SSH channel and the reader.
const STDOUT_BUFFER: usize = 1 << 20;

/// How a remote command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitState {
    Running,
    /// `exit-status`.
    Exited(u32),
    /// `exit-signal`: signal name and message.
    Signaled(String, String),
    /// The channel closed without an exit status (the connection dropped, or the server refused the command).
    Closed,
}

/// A command running on the SSH host.
pub struct ExecProcess {
    pub stdin: ExecStdin,
    pub stdout: ExecStdout,
    pub status: ExecStatus,
}

/// The command's standard input. Shutting it down sends EOF.
pub struct ExecStdin {
    inner: Pin<Box<dyn AsyncWrite + Send + Sync>>,
}

/// The command's standard output; EOF when the command closes it.
pub struct ExecStdout {
    inner: DuplexStream,
}

/// Stderr, exit status and closing; cheap to clone.
#[derive(Clone)]
pub struct ExecStatus {
    shared: Arc<Shared>,
    exit: watch::Receiver<ExitState>,
}

struct Shared {
    stderr: Mutex<Vec<u8>>,
    /// The server answered the exec request with a failure.
    refused: Mutex<bool>,
    closer: tokio::sync::Mutex<Option<russh::ChannelWriteHalf<russh::client::Msg>>>,
}

impl AsyncWrite for ExecStdin {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        self.inner.as_mut().poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_shutdown(cx)
    }
}

impl AsyncRead for ExecStdout {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl ExecStatus {
    /// Everything the command wrote to stderr so far (the last 64 KiB), lossily decoded.
    pub fn stderr(&self) -> String {
        let buf = self.shared.stderr.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub fn state(&self) -> ExitState {
        self.exit.borrow().clone()
    }

    pub fn exit_code(&self) -> Option<u32> {
        match &*self.exit.borrow() {
            ExitState::Exited(c) => Some(*c),
            _ => None,
        }
    }

    pub fn is_finished(&self) -> bool {
        *self.exit.borrow() != ExitState::Running
    }

    /// The server refused to run the command (exec request answered with failure).
    pub fn refused(&self) -> bool {
        *self.shared.refused.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until the channel closes, then returns how the command ended.
    pub async fn wait(&self) -> ExitState {
        let mut rx = self.exit.clone();
        loop {
            let s = rx.borrow_and_update().clone();
            if s != ExitState::Running {
                return s;
            }
            if rx.changed().await.is_err() {
                return rx.borrow().clone();
            }
        }
    }

    /// Closes the channel; the remote command gets EOF/SIGHUP depending on the server.
    pub async fn close(&self) {
        if let Some(w) = self.shared.closer.lock().await.take() {
            let _ = w.eof().await;
            let _ = w.close().await;
        }
    }

    /// A one-line description of how the command ended, with the stderr tail, for error messages.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        match self.state() {
            ExitState::Exited(c) => parts.push(format!("Exit code {c}.")),
            ExitState::Signaled(s, m) if m.is_empty() => parts.push(format!("Killed by signal {s}.")),
            ExitState::Signaled(s, m) => parts.push(format!("Killed by signal {s}: {m}.")),
            ExitState::Closed if self.refused() => parts.push("The server refused to run the command.".into()),
            _ => {}
        }
        let err = self.stderr();
        let err = err.trim();
        if !err.is_empty() {
            let tail: String = err.chars().rev().take(1500).collect::<Vec<_>>().into_iter().rev().collect();
            parts.push(format!("stderr: {tail}"));
        }
        parts.join("\n")
    }
}

/// Wires an exec channel (exec request already sent) into an [`ExecProcess`].
pub(crate) fn spawn_process(channel: russh::Channel<russh::client::Msg>) -> ExecProcess {
    let (read, write) = channel.split();
    let stdin = ExecStdin { inner: Box::pin(write.make_writer()) };
    let (out_w, out_r) = tokio::io::duplex(STDOUT_BUFFER);
    let (exit_tx, exit_rx) = watch::channel(ExitState::Running);
    let shared = Arc::new(Shared {
        stderr: Mutex::new(Vec::new()),
        refused: Mutex::new(false),
        closer: tokio::sync::Mutex::new(Some(write)),
    });
    tokio::spawn(pump(read, out_w, exit_tx, shared.clone()));
    ExecProcess { stdin, stdout: ExecStdout { inner: out_r }, status: ExecStatus { shared, exit: exit_rx } }
}

async fn pump(mut read: ChannelReadHalf, out: DuplexStream, exit: watch::Sender<ExitState>, shared: Arc<Shared>) {
    let mut out = Some(out);
    let mut state = ExitState::Closed;
    while let Some(msg) = read.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                // Keep draining the channel even when nobody reads stdout any more, so one abandoned command
                // cannot stall the whole SSH connection.
                if let Some(w) = out.as_mut()
                    && w.write_all(&data).await.is_err()
                {
                    out = None;
                }
            }
            ChannelMsg::ExtendedData { data, ext } => {
                if ext == 1 {
                    let mut buf = shared.stderr.lock().unwrap_or_else(|e| e.into_inner());
                    buf.extend_from_slice(&data);
                    if buf.len() > STDERR_TAIL {
                        let cut = buf.len() - STDERR_TAIL;
                        buf.drain(..cut);
                    }
                }
            }
            ChannelMsg::ExitStatus { exit_status } => state = ExitState::Exited(exit_status),
            ChannelMsg::ExitSignal { signal_name, error_message, .. } => {
                state = ExitState::Signaled(format!("{signal_name:?}"), error_message)
            }
            ChannelMsg::Failure => *shared.refused.lock().unwrap_or_else(|e| e.into_inner()) = true,
            ChannelMsg::Eof => {
                if let Some(mut w) = out.take() {
                    let _ = w.shutdown().await;
                }
            }
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    if let Some(mut w) = out.take() {
        let _ = w.shutdown().await;
    }
    shared.closer.lock().await.take();
    let _ = exit.send(state);
}
