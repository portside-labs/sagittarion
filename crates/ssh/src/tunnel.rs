//! Local port forwarding: a listener on `127.0.0.1:0` whose connections each get a `direct-tcpip` channel.
//!
//! A tunnel opened with [`SshSession::forward_reconnecting`] outlives its SSH connection: when the connection
//! has dropped (the network went away, the laptop slept, the server restarted), the next local connection
//! makes a new SSH connection with the same settings and carries on through it, on the same local port. The
//! database driver's own reconnect then just works.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use sag_core::CancellationToken;
use tokio::net::{TcpListener, TcpStream};

use crate::session::ConnectOverrides;
use crate::{SshOptions, SshSession};

/// How long opening a forwarded channel may take before the SSH connection is taken for dead (and, when the
/// tunnel can, replaced). A live connection answers in milliseconds; one that died without a word (a
/// network change, sleep) would otherwise wait for the keepalives to give up.
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// A forwarded local port. Dropping it stops the listener and closes every forwarded connection.
pub struct Tunnel {
    pub local_addr: SocketAddr,
    pub remote_host: String,
    pub remote_port: u16,
    cancel: CancellationToken,
    stats: Arc<TunnelStats>,
    link: Arc<Link>,
}

#[derive(Default)]
struct TunnelStats {
    active: AtomicUsize,
    total: AtomicU64,
    last_error: std::sync::Mutex<Option<String>>,
}

impl Tunnel {
    pub fn local_port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Connections being forwarded right now.
    pub fn active_connections(&self) -> usize {
        self.stats.active.load(Ordering::Relaxed)
    }

    /// Connections accepted since the tunnel opened.
    pub fn total_connections(&self) -> u64 {
        self.stats.total.load(Ordering::Relaxed)
    }

    /// Why the most recent connection could not be forwarded (cleared by the next success), for messages
    /// like "the server closed the connection".
    pub fn last_error(&self) -> Option<String> {
        self.stats.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Stops the tunnel now (same as dropping it).
    pub fn close(&self) {
        self.cancel.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// The SSH connection the tunnel uses now (a newer one than it was opened on, after a reconnect).
    pub fn session(&self) -> Arc<SshSession> {
        self.link.get()
    }

    /// How many times the tunnel made a new SSH connection because the previous one had dropped.
    pub fn reconnects(&self) -> u64 {
        self.link.reconnects.load(Ordering::Relaxed)
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel")
            .field("local_addr", &self.local_addr)
            .field("remote", &format!("{}:{}", self.remote_host, self.remote_port))
            .field("active", &self.active_connections())
            .finish()
    }
}

/// The SSH connection a tunnel forwards through, and how to make a new one when it drops.
struct Link {
    current: std::sync::Mutex<Arc<SshSession>>,
    /// `None`: the tunnel lives and dies with the session it was opened on.
    reconnect: Option<(SshOptions, ConnectOverrides)>,
    /// One reconnect at a time: connections that find the session gone together wait for the same new one.
    gate: tokio::sync::Mutex<()>,
    reconnects: AtomicU64,
}

impl Link {
    fn get(&self) -> Arc<SshSession> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The current session, replaced first if it has dropped and the tunnel can reconnect.
    async fn session(&self) -> anyhow::Result<Arc<SshSession>> {
        let s = self.get();
        if !s.is_closed() || self.reconnect.is_none() {
            return Ok(s);
        }
        self.replace(&s).await
    }

    /// Makes a new SSH connection in place of `dead`, unless another forwarded connection already has.
    async fn replace(&self, dead: &Arc<SshSession>) -> anyhow::Result<Arc<SshSession>> {
        let Some((opts, ov)) = &self.reconnect else {
            anyhow::bail!("The SSH connection to {} is closed.", dead.target());
        };
        let _one_at_a_time = self.gate.lock().await;
        let cur = self.get();
        if !Arc::ptr_eq(&cur, dead) && !cur.is_closed() {
            return Ok(cur);
        }
        let target = cur.target();
        tracing::info!("SSH connection to {target} dropped; reconnecting");
        let fresh = SshSession::connect_with(opts.clone(), ov.clone())
            .await
            .with_context(|| format!("The SSH connection to {target} was lost, and connecting again failed"))?;
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        self.reconnects.fetch_add(1, Ordering::Relaxed);
        // Whatever still runs on the old connection is gone with it; let it go cleanly.
        tokio::spawn(async move { cur.close().await });
        Ok(fresh)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // A connection the tunnel made itself has no other owner to close it.
        if self.reconnects.load(Ordering::Relaxed) > 0 {
            let s = self.get();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move { s.close().await });
            } else {
                s.cancel.cancel();
            }
        }
    }
}

pub(crate) async fn open(
    session: &Arc<SshSession>,
    remote_host: &str,
    remote_port: u16,
    reconnect: Option<(SshOptions, ConnectOverrides)>,
) -> anyhow::Result<Tunnel> {
    if session.is_closed() {
        anyhow::bail!("The SSH connection to {} is closed.", session.target());
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| anyhow::anyhow!("Could not open a local port for the tunnel: {e}"))?;
    let local_addr = listener.local_addr()?;
    // A tunnel that reconnects must outlive the session it started on; one that doesn't closes with it.
    let cancel = if reconnect.is_some() { CancellationToken::new() } else { session.cancel.child_token() };
    let stats = Arc::new(TunnelStats::default());
    let link = Arc::new(Link {
        current: std::sync::Mutex::new(session.clone()),
        reconnect,
        gate: tokio::sync::Mutex::new(()),
        reconnects: AtomicU64::new(0),
    });
    tokio::spawn(accept_loop(
        listener,
        link.clone(),
        remote_host.to_string(),
        remote_port,
        cancel.clone(),
        stats.clone(),
    ));
    tracing::debug!("tunnel {local_addr} -> {remote_host}:{remote_port} via {}", session.target());
    Ok(Tunnel { local_addr, remote_host: remote_host.to_string(), remote_port, cancel, stats, link })
}

async fn accept_loop(
    listener: TcpListener,
    link: Arc<Link>,
    host: String,
    port: u16,
    cancel: CancellationToken,
    stats: Arc<TunnelStats>,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            r = listener.accept() => match r {
                Ok((sock, peer)) => {
                    stats.total.fetch_add(1, Ordering::Relaxed);
                    tokio::spawn(forward_one(sock, peer, link.clone(), host.clone(), port, cancel.clone(), stats.clone()));
                }
                Err(e) => {
                    // Out of file descriptors and the like: back off instead of spinning.
                    tracing::warn!("tunnel accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }
}

fn set_error(stats: &TunnelStats, msg: Option<String>) {
    *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = msg;
}

async fn forward_one(
    mut sock: TcpStream,
    peer: SocketAddr,
    link: Arc<Link>,
    host: String,
    port: u16,
    cancel: CancellationToken,
    stats: Arc<TunnelStats>,
) {
    let _ = sock.set_nodelay(true);
    let fail = |msg: String| {
        tracing::warn!("{msg}");
        set_error(&stats, Some(msg));
    };
    let mut session = tokio::select! {
        _ = cancel.cancelled() => return,
        r = link.session() => match r {
            Ok(s) => s,
            Err(e) => return fail(format!("{e:#}")),
        },
    };
    // Twice at most: once on the session as it is, and once more on a new one if that turns out to be dead.
    let mut tries_left = if link.reconnect.is_some() { 2 } else { 1 };
    let channel = loop {
        tries_left -= 1;
        let opened = tokio::select! {
            _ = cancel.cancelled() => return,
            r = tokio::time::timeout(
                CHANNEL_OPEN_TIMEOUT,
                session.handle.channel_open_direct_tcpip(host.as_str(), port as u32, peer.ip().to_string(), peer.port() as u32),
            ) => r,
        };
        let err = match opened {
            Ok(Ok(c)) => break c,
            // The server is there and said no: a new connection would hear the same.
            Ok(Err(russh::Error::ChannelOpenFailure(reason))) => {
                return fail(format!("The SSH server could not open a connection to {host}:{port} ({reason:?})."));
            }
            Ok(Err(other)) => format!("Could not forward a connection to {host}:{port} over SSH: {other}"),
            Err(_) => format!(
                "The SSH server did not answer within {}s when asked to connect to {host}:{port}.",
                CHANNEL_OPEN_TIMEOUT.as_secs()
            ),
        };
        if tries_left == 0 {
            return fail(err);
        }
        tracing::debug!("{err}; trying a new SSH connection");
        session = tokio::select! {
            _ = cancel.cancelled() => return,
            r = link.replace(&session) => match r {
                Ok(s) => s,
                Err(e) => return fail(format!("{e:#}")),
            },
        };
    };
    set_error(&stats, None);
    stats.active.fetch_add(1, Ordering::Relaxed);
    let mut stream = channel.into_stream();
    tokio::select! {
        _ = cancel.cancelled() => {}
        r = tokio::io::copy_bidirectional(&mut sock, &mut stream) => {
            if let Err(e) = r {
                tracing::debug!("tunnel connection to {host}:{port} ended: {e}");
            }
        }
    }
    stats.active.fetch_sub(1, Ordering::Relaxed);
    // Dropping the stream closes the channel; dropping the socket closes the local connection.
}
