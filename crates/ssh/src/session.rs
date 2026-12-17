//! The SSH connection: handshake with host key verification, authentication, channels, SFTP.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use russh::client;
use russh::keys::{Algorithm, PublicKeyOrCertificate};
use russh_sftp::client::SftpSession;
use sag_core::{CancellationToken, SshConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::exec::{self, ExecProcess, ExitState};
use crate::hostkeys::{self, HostKeyStatus, KnownHostEntry, KnownHostsStore};
use crate::tunnel::{self, Tunnel};
use crate::{DirListing, FileEntry, HostKeyPrompt, HostKeyVerifier, SshOptions};

/// TCP connect, and separately the SSH handshake (not counting time spent on a host key prompt).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Authentication, once the handshake is done.
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
const KEEPALIVE: Duration = Duration::from_secs(15);

/// Test and tooling hooks for [`SshSession::connect_with`].
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct ConnectOverrides {
    /// OpenSSH known_hosts files to consult instead of `~/.ssh/known_hosts` and the system file.
    pub openssh_known_hosts: Option<Vec<PathBuf>>,
    /// SSH agent socket (Unix) or pipe (Windows) instead of `SSH_AUTH_SOCK` / the OpenSSH agent pipe.
    pub agent: Option<PathBuf>,
    /// Directory searched for default keys instead of `~/.ssh`.
    pub ssh_dir: Option<PathBuf>,
}

/// One authenticated SSH connection, shared by tunnels, remote commands and the file browser.
pub struct SshSession {
    pub(crate) handle: client::Handle<ClientHandler>,
    config: SshConfig,
    port: u16,
    pub(crate) cancel: CancellationToken,
    sftp: tokio::sync::Mutex<Option<Arc<SftpSession>>>,
    home: tokio::sync::Mutex<Option<String>>,
    shared: Arc<HandlerShared>,
}

/// What a finished remote command printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<u32>,
}

impl SshSession {
    /// Connects, verifies the host key, authenticates.
    pub async fn connect(opts: SshOptions) -> anyhow::Result<Arc<SshSession>> {
        Self::connect_with(opts, ConnectOverrides::default()).await
    }

    #[doc(hidden)]
    pub async fn connect_with(opts: SshOptions, ov: ConnectOverrides) -> anyhow::Result<Arc<SshSession>> {
        let cfg = opts.config.clone();
        let host = cfg.host.trim().to_string();
        if host.is_empty() {
            bail!("No SSH host given.");
        }
        if cfg.user.trim().is_empty() {
            bail!("No SSH user name given for {host}.");
        }
        let port = if cfg.port == 0 { 22 } else { cfg.port };
        let store = KnownHostsStore::new(&opts.known_hosts);
        let openssh = ov.openssh_known_hosts.clone().unwrap_or_else(hostkeys::default_openssh_files);
        let known_types = hostkeys::known_key_types(&store, &openssh, &host, port).await;

        let config = client::Config {
            keepalive_interval: Some(KEEPALIVE),
            keepalive_max: 3,
            nodelay: true,
            inactivity_timeout: None,
            channel_buffer_size: 256,
            preferred: preferred_for(&known_types),
            ..Default::default()
        };

        let tcp = tcp_connect(&host, port).await?;
        let shared = Arc::new(HandlerShared::default());
        let handler = ClientHandler {
            host: host.clone(),
            port,
            store,
            openssh,
            verifier: opts.verifier.clone(),
            accepted: None,
            shared: shared.clone(),
        };
        let mut handle =
            match timed(client::connect_stream(Arc::new(config), tcp, handler), CONNECT_TIMEOUT, &shared.clock).await {
                None => bail!("Timed out waiting for the SSH handshake with {host}:{port}."),
                Some(Err(e)) => return Err(handshake_error(e, &shared, &host, port)),
                Some(Ok(h)) => h,
            };

        let authed = tokio::time::timeout(AUTH_TIMEOUT, crate::auth::authenticate(&mut handle, &opts, &ov, port)).await;
        let failure = match authed {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some(anyhow!("Timed out authenticating as {}@{host}.", cfg.user.trim())),
        };
        if let Some(e) = failure {
            let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
            return Err(e);
        }
        tracing::debug!("ssh connected to {}", cfg.target());
        Ok(Arc::new(SshSession {
            handle,
            config: cfg,
            port,
            cancel: CancellationToken::new(),
            sftp: tokio::sync::Mutex::new(None),
            home: tokio::sync::Mutex::new(None),
            shared,
        }))
    }

    /// `user@host`, or `user@host:port` off port 22.
    pub fn target(&self) -> String {
        let mut c = self.config.clone();
        c.port = self.port;
        c.target()
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    /// The server's authentication banner, if it sent one.
    pub fn banner(&self) -> Option<String> {
        let b = self.shared.banner.lock().unwrap_or_else(|e| e.into_inner());
        if b.trim().is_empty() { None } else { Some(b.clone()) }
    }

    /// The connection dropped or was closed.
    pub fn is_closed(&self) -> bool {
        self.cancel.is_cancelled() || self.handle.is_closed()
    }

    /// A local listener on `127.0.0.1:0`; each connection it accepts is forwarded to
    /// `remote_host:remote_port` as seen from the SSH server. Dropping the [`Tunnel`] stops it.
    pub async fn forward(self: &Arc<Self>, remote_host: &str, remote_port: u16) -> anyhow::Result<Tunnel> {
        tunnel::open(self, remote_host, remote_port, None).await
    }

    /// Like [`forward`](Self::forward), but the tunnel outlives this connection: when it has dropped, the
    /// next connection to the local port makes a new SSH connection with `opts` (the options this one was
    /// made with) and goes through that. The local port stays the same.
    pub async fn forward_reconnecting(
        self: &Arc<Self>,
        remote_host: &str,
        remote_port: u16,
        opts: SshOptions,
    ) -> anyhow::Result<Tunnel> {
        tunnel::open(self, remote_host, remote_port, Some((opts, ConnectOverrides::default()))).await
    }

    #[doc(hidden)]
    pub async fn forward_reconnecting_with(
        self: &Arc<Self>,
        remote_host: &str,
        remote_port: u16,
        opts: SshOptions,
        ov: ConnectOverrides,
    ) -> anyhow::Result<Tunnel> {
        tunnel::open(self, remote_host, remote_port, Some((opts, ov))).await
    }

    /// Runs a command (through the user's login shell, as `ssh host command` does) with piped stdio.
    pub async fn exec(&self, command: &str) -> anyhow::Result<ExecProcess> {
        let ch = self.handle.channel_open_session().await.map_err(|e| self.channel_error(e))?;
        ch.exec(true, command).await.map_err(|e| self.channel_error(e))?;
        Ok(exec::spawn_process(ch))
    }

    /// Runs a command to completion with stdin closed, collecting its output.
    pub async fn run(&self, command: &str, timeout: Duration) -> anyhow::Result<ExecOutput> {
        let mut p = self.exec(command).await?;
        let _ = p.stdin.shutdown().await;
        let work = async {
            let mut out = Vec::new();
            p.stdout.read_to_end(&mut out).await?;
            let state = p.status.wait().await;
            anyhow::Ok((out, state))
        };
        match tokio::time::timeout(timeout, work).await {
            Ok(Ok((out, state))) => Ok(ExecOutput {
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: p.status.stderr(),
                code: match state {
                    ExitState::Exited(c) => Some(c),
                    _ => None,
                },
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                p.status.close().await;
                let short: String = command.chars().take(80).collect();
                bail!("Remote command timed out after {}s: {short}", timeout.as_secs())
            }
        }
    }

    /// Lists a remote directory over SFTP. `~` and `~/…` are the remote home; an empty path is the home too.
    pub async fn read_dir(&self, path: &str) -> anyhow::Result<DirListing> {
        match self.read_dir_once(path).await {
            Ok(l) => Ok(l),
            Err(DirError::Fs(e)) => Err(e),
            Err(DirError::Session(_)) => {
                // The SFTP channel may have died (the server restarted the subsystem): start a new one, once.
                self.sftp.lock().await.take();
                match self.read_dir_once(path).await {
                    Ok(l) => Ok(l),
                    Err(DirError::Fs(e)) | Err(DirError::Session(e)) => Err(e),
                }
            }
        }
    }

    async fn read_dir_once(&self, path: &str) -> Result<DirListing, DirError> {
        let sftp = self.sftp().await.map_err(DirError::Fs)?;
        let mut target = path.trim().to_string();
        if target.is_empty() || target == "~" {
            target = ".".into();
        } else if let Some(rest) = target.strip_prefix("~/") {
            let home = self.sftp_home(&sftp).await.map_err(DirError::Session)?;
            target = join_posix(&home, rest);
        }
        let abs = sftp.canonicalize(target.as_str()).await.map_err(|e| sftp_error(e, &target))?;

        let listing = sftp.read_dir(abs.as_str()).await.map_err(|e| sftp_error(e, &abs))?;
        let mut entries = Vec::new();
        for e in listing {
            let name = e.file_name();
            let meta = e.metadata();
            let ft = meta.file_type();
            let is_symlink = ft.is_symlink();
            let mut is_dir = ft.is_dir();
            let full = join_posix(&abs, &name);
            if is_symlink {
                // Follow the link to tell directories from files; a dangling link stays a file.
                if let Ok(target_meta) = sftp.metadata(full.as_str()).await {
                    is_dir = target_meta.file_type().is_dir();
                }
            }
            entries.push(FileEntry {
                name,
                path: full,
                is_dir,
                is_symlink,
                size: meta.size.unwrap_or(0),
                mtime: meta.mtime.map(|t| t as i64),
            });
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        let parent = if abs == "/" { None } else { Some(parent_posix(&abs)) };
        Ok(DirListing { path: abs, parent, entries })
    }

    /// The remote home directory: where SFTP starts, else `$HOME` from a shell.
    pub async fn home_dir(&self) -> Option<String> {
        if let Some(h) = self.home.lock().await.clone() {
            return Some(h);
        }
        let found = match self.sftp().await {
            Ok(sftp) => self.sftp_home(&sftp).await.ok(),
            Err(_) => None,
        };
        let found = match found {
            Some(h) => Some(h),
            None => self
                .run("sh -c 'printf %s \"$HOME\"'", Duration::from_secs(15))
                .await
                .ok()
                .map(|o| o.stdout.trim().to_string())
                .filter(|h| h.starts_with('/')),
        };
        if let Some(h) = &found {
            *self.home.lock().await = Some(h.clone());
        }
        found
    }

    async fn sftp_home(&self, sftp: &SftpSession) -> anyhow::Result<String> {
        if let Some(h) = self.home.lock().await.clone() {
            return Ok(h);
        }
        let h = sftp.canonicalize(".").await.map_err(|e| anyhow!("Could not find the remote home directory: {e}"))?;

        *self.home.lock().await = Some(h.clone());
        Ok(h)
    }

    async fn sftp(&self) -> anyhow::Result<Arc<SftpSession>> {
        let mut guard = self.sftp.lock().await;
        if let Some(s) = guard.as_ref() {
            return Ok(s.clone());
        }
        let ch = self.handle.channel_open_session().await.map_err(|e| self.channel_error(e))?;
        ch.request_subsystem(true, "sftp").await.map_err(|e| self.channel_error(e))?;
        let s = tokio::time::timeout(Duration::from_secs(20), SftpSession::new(ch.into_stream()))
            .await
            .map_err(|_| anyhow!("SFTP did not start on {}. Type the database path manually.", self.target()))?
            .map_err(|e| anyhow!("SFTP is not available on this server ({e}). Type the database path manually."))?;
        s.set_timeout(30);
        let s = Arc::new(s);
        *guard = Some(s.clone());
        Ok(s)
    }

    /// Closes tunnels, SFTP and the connection.
    pub async fn close(&self) {
        self.cancel.cancel();
        if let Some(s) = self.sftp.lock().await.take() {
            let _ = s.close().await;
        }
        let _ = self.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    }

    fn channel_error(&self, e: russh::Error) -> anyhow::Error {
        if self.is_closed() {
            return anyhow!("The SSH connection to {} is closed.", self.target());
        }
        match e {
            russh::Error::ChannelOpenFailure(reason) => {
                anyhow!("The SSH server {} refused to open a channel ({reason:?}).", self.target())
            }
            russh::Error::SendError | russh::Error::RecvError | russh::Error::Disconnect => {
                anyhow!("The SSH connection to {} is closed.", self.target())
            }
            other => anyhow!("SSH channel error on {}: {other}", self.target()),
        }
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl std::fmt::Debug for SshSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSession").field("target", &self.target()).field("closed", &self.is_closed()).finish()
    }
}

enum DirError {
    /// A file system answer (no such directory, permission denied): retrying will not help.
    Fs(anyhow::Error),
    /// The SFTP channel failed.
    Session(anyhow::Error),
}

fn sftp_error(e: russh_sftp::client::error::Error, path: &str) -> DirError {
    use russh_sftp::client::error::Error as E;
    use russh_sftp::protocol::StatusCode;
    match e {
        E::Status(s) => DirError::Fs(match s.status_code {
            StatusCode::NoSuchFile => anyhow!("No such file or directory on the remote host: {path}"),
            StatusCode::PermissionDenied => anyhow!("Permission denied: {path}"),
            _ if !s.error_message.is_empty() => anyhow!("{}: {path}", s.error_message),
            other => anyhow!("{other:?}: {path}"),
        }),
        other => DirError::Session(anyhow!("SFTP failed while reading {path}: {other}")),
    }
}

fn join_posix(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn parent_posix(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => trimmed[..i].to_string(),
    }
}

/// Key types already on record go first, so the server presents a key we know (as OpenSSH does).
fn preferred_for(known: &[String]) -> russh::Preferred {
    let mut p = russh::Preferred::default();
    if known.is_empty() {
        return p;
    }
    let mut keys: Vec<Algorithm> = p.key.to_vec();
    keys.sort_by_key(|a| if known.iter().any(|k| k == key_type_of_alg(a)) { 0 } else { 1 });
    p.key = Cow::Owned(keys);
    p
}

fn key_type_of_alg(a: &Algorithm) -> &str {
    match a {
        Algorithm::Rsa { .. } => "ssh-rsa",
        other => other.as_str(),
    }
}

async fn tcp_connect(host: &str, port: u16) -> anyhow::Result<TcpStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let addrs: Vec<std::net::SocketAddr> =
        match tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, port))).await {
            Err(_) => bail!("Timed out looking up {host}."),
            Ok(Err(_)) => bail!("Host not found: {host}"),
            Ok(Ok(a)) => a.collect(),
        };
    if addrs.is_empty() {
        bail!("Host not found: {host}");
    }
    let mut last: Option<std::io::Error> = None;
    for a in addrs {
        match tokio::time::timeout_at(deadline, TcpStream::connect(a)).await {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) => last = Some(e),
            Err(_) => bail!("Timed out connecting to {host}:{port}."),
        }
    }
    let e = last.unwrap_or_else(|| std::io::Error::other("no address"));
    use std::io::ErrorKind as K;
    Err(match e.kind() {
        K::ConnectionRefused => anyhow!("Connection refused by {host}:{port}. Is an SSH server listening there?"),
        K::HostUnreachable | K::NetworkUnreachable => anyhow!("{host} is unreachable from this machine."),
        K::TimedOut => anyhow!("Timed out connecting to {host}:{port}."),
        _ => anyhow!("Could not connect to {host}:{port}: {e}"),
    })
}

fn handshake_error(e: anyhow::Error, shared: &HandlerShared, host: &str, port: u16) -> anyhow::Error {
    if let Some(r) = shared.rejection.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return anyhow!(r);
    }
    match e.downcast_ref::<russh::Error>() {
        Some(russh::Error::UnknownKey) => anyhow!("Host key rejected: the connection to {host}:{port} was aborted."),
        Some(russh::Error::Version) => anyhow!("{host}:{port} did not answer as an SSH server."),
        Some(russh::Error::Disconnect) | Some(russh::Error::HUP) => {
            anyhow!("{host}:{port} closed the connection during the SSH handshake.")
        }
        Some(russh::Error::IO(io)) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
            anyhow!("{host}:{port} closed the connection during the SSH handshake.")
        }
        Some(russh::Error::NoCommonAlgo { kind, theirs, .. }) => {
            anyhow!("No common {kind:?} algorithm with {host}:{port}; the server offers {}.", theirs.join(", "))
        }
        _ => anyhow!("SSH handshake with {host}:{port} failed: {e:#}"),
    }
}

/// Time spent waiting for the user on a host key prompt does not count towards the handshake timeout.
#[derive(Default)]
pub(crate) struct PromptClock {
    state: Mutex<(Option<Instant>, Duration)>,
}

impl PromptClock {
    fn start(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(Instant::now());
    }

    fn stop(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = s.0.take() {
            s.1 += t.elapsed();
        }
    }

    /// Whether a prompt is open, and the total time spent in prompts.
    fn paused(&self) -> (bool, Duration) {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match s.0 {
            Some(t) => (true, s.1 + t.elapsed()),
            None => (false, s.1),
        }
    }
}

async fn timed<F: std::future::Future>(fut: F, budget: Duration, clock: &PromptClock) -> Option<F::Output> {
    let start = Instant::now();
    // Only prompt time from now on counts as paused.
    let (_, before) = clock.paused();
    let mut fut = std::pin::pin!(fut);
    loop {
        let (prompting, paused) = clock.paused();
        let used = start.elapsed().saturating_sub(paused.saturating_sub(before));
        let wait = if prompting {
            Duration::from_millis(250)
        } else if used >= budget {
            return None;
        } else {
            budget - used
        };
        tokio::select! {
            r = &mut fut => return Some(r),
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[derive(Default)]
pub(crate) struct HandlerShared {
    clock: PromptClock,
    /// Why the host key was refused, when it was.
    rejection: Mutex<Option<String>>,
    banner: Mutex<String>,
}

pub(crate) struct ClientHandler {
    host: String,
    port: u16,
    store: KnownHostsStore,
    openssh: Vec<PathBuf>,
    verifier: Arc<dyn HostKeyVerifier>,
    /// The key accepted at the first key exchange; re-keys present it again.
    accepted: Option<Vec<u8>>,
    shared: Arc<HandlerShared>,
}

impl ClientHandler {
    fn reject(&self, why: String) -> bool {
        *self.shared.rejection.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
        false
    }
}

impl client::Handler for ClientHandler {
    type Error = anyhow::Error;

    async fn auth_banner(&mut self, banner: &str, _session: &mut client::Session) -> Result<(), Self::Error> {
        self.shared.banner.lock().unwrap_or_else(|e| e.into_inner()).push_str(banner);
        Ok(())
    }

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(self.reject(format!("{} presented a host certificate, which is not supported.", self.host)));
        };
        let blob = key.to_bytes().context("could not encode the server's host key")?;
        if self.accepted.as_deref() == Some(blob.as_slice()) {
            return Ok(true);
        }
        let status = hostkeys::check_host_key(&self.store, &self.openssh, &self.host, self.port, &blob).await;
        let (changed, previous_fingerprint) = match status {
            HostKeyStatus::Trusted => {
                self.accepted = Some(blob);
                return Ok(true);
            }
            HostKeyStatus::Revoked => {
                return Ok(self.reject(format!(
                    "The host key of {} is marked @revoked in known_hosts; the connection was refused.",
                    self.host
                )));
            }
            HostKeyStatus::Unknown => (false, None),
            HostKeyStatus::Changed { previous_fingerprint } => (true, previous_fingerprint),
        };
        if self.accepted.is_some() {
            // The server switched keys during a re-key: never silently accept that.
            return Ok(self.reject(format!("{} presented a different host key during re-keying.", self.host)));
        }
        let prompt = HostKeyPrompt {
            host: self.host.clone(),
            port: self.port,
            key_type: hostkeys::key_type_of_blob(&blob),
            fingerprint: hostkeys::fingerprint_sha256(&blob),
            changed,
            previous_fingerprint,
        };
        self.shared.clock.start();
        let ok = self.verifier.confirm(prompt).await;
        self.shared.clock.stop();
        if !ok {
            return Ok(
                self.reject(format!("Host key rejected: the connection to {}:{} was aborted.", self.host, self.port))
            );
        }
        if let Err(e) = self.store.save(KnownHostEntry::new(&self.host, self.port, &blob)).await {
            tracing::warn!("could not save the host key of {}: {e:#}", self.host);
        }
        self.accepted = Some(blob);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_paths() {
        assert_eq!(parent_posix("/home/u/db"), "/home/u");
        assert_eq!(parent_posix("/home"), "/");
        assert_eq!(join_posix("/", "etc"), "/etc");
        assert_eq!(join_posix("/home/u", "a.db"), "/home/u/a.db");
    }

    #[test]
    fn known_key_types_go_first() {
        let p = preferred_for(&["ssh-rsa".to_string()]);
        assert!(matches!(p.key[0], Algorithm::Rsa { .. }));
        let p = preferred_for(&[]);
        assert_eq!(p.key[0], Algorithm::Ed25519);
        let p = preferred_for(&["ecdsa-sha2-nistp384".to_string()]);
        assert_eq!(p.key[0].as_str(), "ecdsa-sha2-nistp384");
        assert_eq!(p.key[1], Algorithm::Ed25519);
    }

    #[tokio::test]
    async fn prompt_time_does_not_count() {
        let clock = PromptClock::default();
        clock.start();
        let r = timed(tokio::time::sleep(Duration::from_millis(300)), Duration::from_millis(100), &clock).await;
        assert!(r.is_some());
        clock.stop();
        let r = timed(tokio::time::sleep(Duration::from_millis(300)), Duration::from_millis(100), &clock).await;
        assert!(r.is_none());
    }
}
