//! Local port forwarding: a listener on `127.0.0.1:0` whose connections each get a `direct-tcpip` channel.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use sag_core::CancellationToken;
use tokio::net::{TcpListener, TcpStream};

use crate::SshSession;

/// A forwarded local port. Dropping it stops the listener and closes every forwarded connection.
pub struct Tunnel {
    pub local_addr: SocketAddr,
    pub remote_host: String,
    pub remote_port: u16,
    cancel: CancellationToken,
    stats: Arc<TunnelStats>,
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

pub(crate) async fn open(session: &Arc<SshSession>, remote_host: &str, remote_port: u16) -> anyhow::Result<Tunnel> {
    if session.is_closed() {
        anyhow::bail!("The SSH connection to {} is closed.", session.target());
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| anyhow::anyhow!("Could not open a local port for the tunnel: {e}"))?;
    let local_addr = listener.local_addr()?;
    let cancel = session.cancel.child_token();
    let stats = Arc::new(TunnelStats::default());
    tokio::spawn(accept_loop(
        listener,
        session.clone(),
        remote_host.to_string(),
        remote_port,
        cancel.clone(),
        stats.clone(),
    ));
    tracing::debug!("tunnel {local_addr} -> {remote_host}:{remote_port} via {}", session.target());
    Ok(Tunnel { local_addr, remote_host: remote_host.to_string(), remote_port, cancel, stats })
}

async fn accept_loop(
    listener: TcpListener,
    session: Arc<SshSession>,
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
                    tokio::spawn(forward_one(sock, peer, session.clone(), host.clone(), port, cancel.clone(), stats.clone()));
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

async fn forward_one(
    mut sock: TcpStream,
    peer: SocketAddr,
    session: Arc<SshSession>,
    host: String,
    port: u16,
    cancel: CancellationToken,
    stats: Arc<TunnelStats>,
) {
    let _ = sock.set_nodelay(true);
    let opened = tokio::select! {
        _ = cancel.cancelled() => return,
        r = session.handle.channel_open_direct_tcpip(host.as_str(), port as u32, peer.ip().to_string(), peer.port() as u32) => r,
    };
    let channel = match opened {
        Ok(c) => c,
        Err(e) => {
            let msg = match e {
                russh::Error::ChannelOpenFailure(reason) => {
                    format!("The SSH server could not open a connection to {host}:{port} ({reason:?}).")
                }
                other => format!("Could not forward a connection to {host}:{port} over SSH: {other}"),
            };
            tracing::warn!("{msg}");
            *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            return;
        }
    };
    *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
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
