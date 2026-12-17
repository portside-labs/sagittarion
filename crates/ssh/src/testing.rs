//! An in-process SSH server for tests (feature `test-server`): password, keyboard-interactive and public key
//! authentication, `exec` (run through the local `sh -c`, or `cmd /C` on Windows), `direct-tcpip` and an SFTP
//! subsystem serving the local file system with a chosen home directory.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use russh::keys::{PrivateKey, PublicKey};
use russh::server::{self, Auth, Msg, Session};
use russh::{Channel, ChannelId, ChannelMsg, MethodKind, MethodSet};
use russh_sftp::protocol::{
    Attrs, File, FileAttributes, Handle, Name, SftpHandle, SftpString, Status, StatusCode, Version,
};
use sag_core::CancellationToken;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How the test server behaves.
#[derive(Clone)]
pub struct TestServerConfig {
    pub host_key: PrivateKey,
    pub user: String,
    /// Accepted password (`password` and `keyboard-interactive`).
    pub password: Option<String>,
    /// Offer only keyboard-interactive for passwords, like servers with `PasswordAuthentication no`.
    pub keyboard_interactive_only: bool,
    pub authorized_keys: Vec<PublicKey>,
    /// Working directory of commands and the SFTP home.
    pub home: PathBuf,
    /// Refuse `direct-tcpip`, like `AllowTcpForwarding no`.
    pub refuse_forwarding: bool,
}

impl TestServerConfig {
    pub fn new(host_key_openssh: &str, user: &str, home: impl Into<PathBuf>) -> anyhow::Result<Self> {
        Ok(TestServerConfig {
            host_key: PrivateKey::from_openssh(host_key_openssh)?,
            user: user.into(),
            password: None,
            keyboard_interactive_only: false,
            authorized_keys: Vec::new(),
            home: home.into(),
            refuse_forwarding: false,
        })
    }
}

/// A running server; stops when dropped.
pub struct TestServer {
    pub addr: SocketAddr,
    stop: CancellationToken,
    stats: Arc<Stats>,
}

#[derive(Default)]
struct Stats {
    connections: AtomicUsize,
    execs: AtomicUsize,
    forwards: AtomicUsize,
    active_forwards: AtomicUsize,
    /// Cancelled by [`TestServer::drop_connections`]; connections accepted after that get a new one.
    kick: std::sync::Mutex<CancellationToken>,
}

impl TestServer {
    pub async fn start(cfg: TestServerConfig) -> anyhow::Result<TestServer> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let mut methods = MethodSet::empty();
        if cfg.password.is_some() {
            if !cfg.keyboard_interactive_only {
                methods.push(MethodKind::Password);
            }
            methods.push(MethodKind::KeyboardInteractive);
        }
        if !cfg.authorized_keys.is_empty() {
            methods.push(MethodKind::PublicKey);
        }
        let config = Arc::new(server::Config {
            methods,
            keys: vec![cfg.host_key.clone()],
            auth_rejection_time: std::time::Duration::from_millis(10),
            auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
            inactivity_timeout: None,
            ..Default::default()
        });
        let stop = CancellationToken::new();
        let stats = Arc::new(Stats::default());
        let cfg = Arc::new(cfg);
        let (s2, st2) = (stop.clone(), stats.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = s2.cancelled() => break,
                    r = listener.accept() => {
                        let Ok((sock, _)) = r else { continue };
                        st2.connections.fetch_add(1, Ordering::Relaxed);
                        let handler = Srv { cfg: cfg.clone(), channels: HashMap::new(), stats: st2.clone() };
                        let config = config.clone();
                        let stop = s2.clone();
                        let kick = st2.kick.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        tokio::spawn(async move {
                            if let Ok(running) = server::run_stream(config, sock, handler).await {
                                let handle = running.handle();
                                tokio::select! {
                                    _ = stop.cancelled() => {}
                                    _ = kick.cancelled() => {
                                        // The session runs on its own task: end it from the server's side.
                                        let _ = handle.disconnect(russh::Disconnect::ByApplication, "kicked".into(), "en".into()).await;
                                    }
                                    _ = running => {}
                                }
                            }
                        });
                    }
                }
            }
        });
        Ok(TestServer { addr, stop, stats })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn connections(&self) -> usize {
        self.stats.connections.load(Ordering::Relaxed)
    }

    pub fn execs(&self) -> usize {
        self.stats.execs.load(Ordering::Relaxed)
    }

    pub fn forwards(&self) -> usize {
        self.stats.forwards.load(Ordering::Relaxed)
    }

    /// Forwarded connections still open on the server side.
    pub fn active_forwards(&self) -> usize {
        self.stats.active_forwards.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    /// Cuts every open connection, as a network drop or a server restart would, and keeps accepting new ones.
    pub fn drop_connections(&self) {
        let mut k = self.stats.kick.lock().unwrap_or_else(|e| e.into_inner());
        k.cancel();
        *k = CancellationToken::new();
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Srv {
    cfg: Arc<TestServerConfig>,
    channels: HashMap<ChannelId, Channel<Msg>>,
    stats: Arc<Stats>,
}

impl Srv {
    fn methods(&self) -> MethodSet {
        let mut m = MethodSet::empty();
        if self.cfg.password.is_some() {
            if !self.cfg.keyboard_interactive_only {
                m.push(MethodKind::Password);
            }
            m.push(MethodKind::KeyboardInteractive);
        }
        if !self.cfg.authorized_keys.is_empty() {
            m.push(MethodKind::PublicKey);
        }
        m
    }

    fn reject(&self) -> Auth {
        Auth::Reject { proceed_with_methods: Some(self.methods()), partial_success: false }
    }
}

impl server::Handler for Srv {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if !self.cfg.keyboard_interactive_only
            && user == self.cfg.user
            && self.cfg.password.as_deref() == Some(password)
        {
            return Ok(Auth::Accept);
        }
        Ok(self.reject())
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _submethods: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if self.cfg.password.is_none() || user != self.cfg.user {
            return Ok(self.reject());
        }
        match response {
            None => Ok(Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: vec![("Password: ".into(), false)].into(),
            }),
            Some(mut r) => {
                let answer = r.next().map(|b| String::from_utf8_lossy(&b).into_owned());
                if answer.as_deref() == self.cfg.password.as_deref() { Ok(Auth::Accept) } else { Ok(self.reject()) }
            }
        }
    }

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        offer: server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == self.cfg.user && self.cfg.authorized_keys.iter().any(|k| k.key_data() == offer.public_key.key_data())
        {
            Ok(Auth::Accept)
        } else {
            Ok(self.reject())
        }
    }

    async fn auth_publickey(&mut self, user: &str, key: server::VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        if user == self.cfg.user && self.cfg.authorized_keys.iter().any(|k| k.key_data() == key.public_key.key_data()) {
            Ok(Auth::Accept)
        } else {
            Ok(self.reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let id = channel.id();
        reply.accept().await;
        self.channels.insert(id, channel);
        Ok(())
    }

    async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
        let Some(channel) = self.channels.remove(&id) else {
            session.channel_failure(id)?;
            return Ok(());
        };
        session.channel_success(id)?;
        self.stats.execs.fetch_add(1, Ordering::Relaxed);
        let command = String::from_utf8_lossy(data).into_owned();
        tokio::spawn(run_command(channel, command, self.cfg.home.clone()));
        Ok(())
    }

    async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
        match (name, self.channels.remove(&id)) {
            ("sftp", Some(channel)) => {
                session.channel_success(id)?;
                let home = std::fs::canonicalize(&self.cfg.home).unwrap_or_else(|_| self.cfg.home.clone());
                russh_sftp::server::run(channel.into_stream(), Sftp { home, dirs: HashMap::new(), next: 0 }).await;
            }
            _ => session.channel_failure(id)?,
        }
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.cfg.refuse_forwarding {
            reply.reject(russh::ChannelOpenFailure::AdministrativelyProhibited).await;
            return Ok(());
        }
        let Ok(mut sock) = TcpStream::connect((host, port as u16)).await else {
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        reply.accept().await;
        self.stats.forwards.fetch_add(1, Ordering::Relaxed);
        let stats = self.stats.clone();
        stats.active_forwards.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut stream).await;
            stats.active_forwards.fetch_sub(1, Ordering::Relaxed);
        });
        Ok(())
    }
}

/// Runs a command locally with the channel as its stdio; sends the exit status, EOF and close.
async fn run_command(channel: Channel<Msg>, command: String, home: PathBuf) {
    let (mut read, write) = channel.split();
    #[cfg(windows)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(&command);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(&command);
        c
    };
    cmd.current_dir(&home).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut err = write.make_writer_ext(Some(1));
            let _ = err.write_all(format!("cannot run: {e}\n").as_bytes()).await;
            let _ = write.exit_status(127).await;
            let _ = write.eof().await;
            let _ = write.close().await;
            return;
        }
    };
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let mut out_w = write.make_writer();
    let mut err_w = write.make_writer_ext(Some(1));
    let out_task = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdout, &mut out_w).await;
    });
    let err_task = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stderr, &mut err_w).await;
    });
    let mut client_gone = false;
    let status = loop {
        tokio::select! {
            st = child.wait() => break st.ok(),
            msg = read.wait() => match msg {
                Some(ChannelMsg::Data { data }) => {
                    if let Some(s) = stdin.as_mut()
                        && s.write_all(&data).await.is_err()
                    {
                        stdin = None;
                    }
                }
                Some(ChannelMsg::Eof) => stdin = None,
                Some(ChannelMsg::Close) | None => {
                    client_gone = true;
                    let _ = child.start_kill();
                    break child.wait().await.ok();
                }
                _ => {}
            }
        }
    };
    let _ = out_task.await;
    let _ = err_task.await;
    if !client_gone {
        let code = status.and_then(|s| s.code()).unwrap_or(255) as u32;
        let _ = write.exit_status(code).await;
        let _ = write.eof().await;
        let _ = write.close().await;
    }
}

/// A read-only SFTP server over the local file system.
struct Sftp {
    home: PathBuf,
    dirs: HashMap<String, (PathBuf, bool)>,
    next: u64,
}

fn attrs_of(path: &Path, follow: bool) -> Result<FileAttributes, StatusCode> {
    let meta = if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
    match meta {
        Ok(m) => Ok(FileAttributes::from(&m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StatusCode::NoSuchFile),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(StatusCode::PermissionDenied),
        Err(_) => Err(StatusCode::Failure),
    }
}

impl Sftp {
    fn resolve(&self, path: &str) -> PathBuf {
        if path.is_empty() || path == "." {
            self.home.clone()
        } else if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.home.join(path)
        }
    }
}

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _version: u32, _extensions: HashMap<String, String>) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let p = self.resolve(&path);
        let canon = std::fs::canonicalize(&p).map_err(|_| StatusCode::NoSuchFile)?;
        let s = canon.to_string_lossy().replace('\\', "/");
        Ok(Name { id, files: vec![File::dummy(s)] })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let p = self.resolve(&path);
        if !p.is_dir() {
            return Err(StatusCode::NoSuchFile);
        }
        self.next += 1;
        let h = format!("d{}", self.next);
        self.dirs.insert(h.clone(), (p, false));
        Ok(Handle { id, handle: SftpHandle::from(h) })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let Some((dir, done)) = self.dirs.get_mut(&key) else { return Err(StatusCode::Failure) };
        if *done {
            return Err(StatusCode::Eof);
        }
        *done = true;
        let mut files = Vec::new();
        for e in std::fs::read_dir(&*dir).map_err(|_| StatusCode::Failure)?.flatten() {
            let attrs = attrs_of(&e.path(), false).unwrap_or_default();
            files.push(File::new(e.file_name().to_string_lossy().into_owned(), attrs));
        }
        Ok(Name { id, files })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.dirs.remove(&*String::from_utf8_lossy(handle.as_bytes()));
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        Ok(Attrs { id, attrs: attrs_of(&self.resolve(&path), true)? })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        Ok(Attrs { id, attrs: attrs_of(&self.resolve(&path), false)? })
    }
}

/// Reads everything a TCP echo peer sends back (test helper).
pub async fn echo_server() -> anyhow::Result<(SocketAddr, CancellationToken)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let stop = CancellationToken::new();
    let s2 = stop.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = s2.cancelled() => break,
                r = listener.accept() => {
                    let Ok((mut sock, _)) = r else { continue };
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 16 * 1024];
                        loop {
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => if sock.write_all(&buf[..n]).await.is_err() { break },
                            }
                        }
                    });
                }
            }
        }
    });
    Ok((addr, stop))
}

/// Test-only key material (generated with ssh-keygen for these tests; never used anywhere else).
pub mod keys {
    /// Host key of the test server.
    pub const HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\nQyNTUxOQAAACCyOi1Fl5sNvTvYjqAdCaRMASfg2bcON23B66nku7IvFAAAAJB1AN8IdQDf\nCAAAAAtzc2gtZWQyNTUxOQAAACCyOi1Fl5sNvTvYjqAdCaRMASfg2bcON23B66nku7IvFA\nAAAECIMrNBObtj+oacvVSpHbNHoD+eubqm+m3QrBskcH5/hbI6LUWXmw29O9iOoB0JpEwB\nJ+DZtw43bcHrqeS7si8UAAAADHRlc3RAZXhhbXBsZQE=\n-----END OPENSSH PRIVATE KEY-----\n";
    pub const HOST_KEY_PUB: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILI6LUWXmw29O9iOoB0JpEwBJ+DZtw43bcHrqeS7si8U test@example";
    /// A second host key, to simulate a server whose key changed.
    pub const OTHER_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\nQyNTUxOQAAACBYZVbWTgWOCV6qk6p4sYQuURiU8ue3ubnEnOEFFpMhOwAAAJD2HTco9h03\nKAAAAAtzc2gtZWQyNTUxOQAAACBYZVbWTgWOCV6qk6p4sYQuURiU8ue3ubnEnOEFFpMhOw\nAAAEA3zEz1xhAMB15AHtdE43aOiDESCEMQ76JRnubFeDphPFhlVtZOBY4JXqqTqnixhC5R\nGJTy57e5ucSc4QUWkyE7AAAADW90aGVyQGV4YW1wbGU=\n-----END OPENSSH PRIVATE KEY-----\n";
    pub const OTHER_HOST_KEY_PUB: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFhlVtZOBY4JXqqTqnixhC5RGJTy57e5ucSc4QUWkyE7 other@example";
    /// An unencrypted Ed25519 client key.
    pub const CLIENT_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\nQyNTUxOQAAACB7KXdaDP4ByVuhsRzkQQvQNL9PSgUdyis8KwxrFc7hKgAAAJBKBBf5SgQX\n+QAAAAtzc2gtZWQyNTUxOQAAACB7KXdaDP4ByVuhsRzkQQvQNL9PSgUdyis8KwxrFc7hKg\nAAAED5PAm3lPvCpBqd4GjuHHYAPiiC7cEtEF2XOKGVrn6Mq3spd1oM/gHJW6GxHORBC9A0\nv09KBR3KKzwrDGsVzuEqAAAABmNsaWVudAECAwQFBgc=\n-----END OPENSSH PRIVATE KEY-----\n";
    pub const CLIENT_KEY_PUB: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHspd1oM/gHJW6GxHORBC9A0v09KBR3KKzwrDGsVzuEq client";
    /// An Ed25519 client key encrypted with the passphrase `s3cret`.
    pub const CLIENT_KEY_ENCRYPTED: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABBM5sGqJB\n9x8yDUtK4mo/14AAAAGAAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIKh9A+xRaQ34+Iel\nYxO1DpfqzpefHfFBBZ/Va7g2Wod1AAAAkKE13EBmDo30cVM6kesbCd7uAlS4WlO0S2/HLa\nZogpLTogtzJ61EoXmLEtH+AkLgiEuZEh66/Nei/Ai19U1Acqp9pF6ZdOkVspOTCBnD8rNe\nL/BrM9QR1lBGzLrcO7jIUwjLERnEDW8DsyDjH3qDrbRlBtGMWeHfFnTBkIQMPqDazY6zPk\n/eMSOiIl1jSPJTYw==\n-----END OPENSSH PRIVATE KEY-----\n";
    pub const CLIENT_KEY_ENCRYPTED_PUB: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKh9A+xRaQ34+IelYxO1DpfqzpefHfFBBZ/Va7g2Wod1 enc";
    /// An unencrypted RSA client key.
    pub const CLIENT_KEY_RSA: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAABFwAAAAdzc2gtcn\nNhAAAAAwEAAQAAAQEAxV4rnzGALlFIOluVEmVg5ThGAWj2YeBRpV27J4ezxAFpRjkQXhCR\nTKtWkl/e6O1PCEucWqkmHWaikmAZQTwJWHzCFSNWpJIqiUJsO+Z5kSPxYtf9l3rUWDHFbz\nfGjVaigSb80UeRxsncgFArKRKv8OyeTPmSqHnaSKZ418PsLyr3G/3QAfhBIoykqAAyg/B3\nMWlj73BBZkEorfXjDdPe/5khrDx5iXza/KYaQxyzWJNfe4ST8fhKotBmG0a6LtrwwlJOQH\nz8uK8kbhtJDfmpkK9EQ8FZ9JYnxVBoHr+s9zkPnwZ2P7MGy1GwGV8yrfbB3ysyR0dZy07/\n0grgpuPbEQAAA8BoKuyeaCrsngAAAAdzc2gtcnNhAAABAQDFXiufMYAuUUg6W5USZWDlOE\nYBaPZh4FGlXbsnh7PEAWlGORBeEJFMq1aSX97o7U8IS5xaqSYdZqKSYBlBPAlYfMIVI1ak\nkiqJQmw75nmRI/Fi1/2XetRYMcVvN8aNVqKBJvzRR5HGydyAUCspEq/w7J5M+ZKoedpIpn\njXw+wvKvcb/dAB+EEijKSoADKD8HcxaWPvcEFmQSit9eMN097/mSGsPHmJfNr8phpDHLNY\nk197hJPx+Eqi0GYbRrou2vDCUk5AfPy4ryRuG0kN+amQr0RDwVn0lifFUGgev6z3OQ+fBn\nY/swbLUbAZXzKt9sHfKzJHR1nLTv/SCuCm49sRAAAAAwEAAQAAAQEAq1ngwWs2f//tl0zf\nlYMSpq8+iAbasYsRF2LTE7TLK4aWIXN1dFUp8MhodthpLQyqqucKLePgxXHP/wkTpAE9k+\ndskPGHTYXhDB3w3ehw7sOn1Er1TchEBvXfFXn1Fcx7dWml4QQj2dRzbassbZJd0et8XBPp\ncf+otZ5iF+Fvclpye+Yg0tTtC+CXGRcAKN4vTqs7wZLcDcEXFuhn+pWH92CLhxplYkLPZ9\n992Phi7IKqk1xyifydRBpTp1BScUvIQPEkGeE1fTnn4chog78qWXdhQ/5eR1y6Oip0k/Sn\nsm7F/Bp39cUiyNBvUIFviFhmIpQAX4Qs8Kp7Rdyssc6RaQAAAIAGQQzE0NqQhTRZZBLVcE\njOdMoPUBKbklsdjaICatEnOcVpD9KyMYijmrO3admUPxrhq1FS6OG2dkUSzuSy2fY8+UZI\nwVn4XyKJg/4MXFNXDoLfp82tbnN710a/qnL4jhueLS2wCcEsEguO8Y3aCWBzalhsSHr4os\nAEDfw54g9QeQAAAIEA6IW0IJNW7qkIoSSVJFxUctmIB9KX1+RTxDmBmRzBaCgNbVhJObFq\nI7+0p8EB9xQVXEYj3hOI+GU1QDA0CJ3udqyZxXG+x+480XrSxMuCbe3OO3EPGij15SZ3Md\nMpy7WdAxyAZWYy+akC6LFkIWdr/EqsuAYqROuaIBQxK/yh9BMAAACBANlLyTf2hL5IZOkK\ngQ0X7rHnVTktOE+7nvUI5ZFU8LnlKIJcSs2dBhC3dqd7DGtP/oZqlzTGCycUkMGBRKCyDj\nABZVQ7wTAFBVsBZEaeahqHF7vA0VsiXhrMQIxWbqOFcpTlplfmsjc9DhHY1lgc+mD2eEFZ\ngZfoNni04QvJdXDLAAAAA3JzYQECAwQFBgc=\n-----END OPENSSH PRIVATE KEY-----\n";
    pub const CLIENT_KEY_RSA_PUB: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQDFXiufMYAuUUg6W5USZWDlOEYBaPZh4FGlXbsnh7PEAWlGORBeEJFMq1aSX97o7U8IS5xaqSYdZqKSYBlBPAlYfMIVI1akkiqJQmw75nmRI/Fi1/2XetRYMcVvN8aNVqKBJvzRR5HGydyAUCspEq/w7J5M+ZKoedpIpnjXw+wvKvcb/dAB+EEijKSoADKD8HcxaWPvcEFmQSit9eMN097/mSGsPHmJfNr8phpDHLNYk197hJPx+Eqi0GYbRrou2vDCUk5AfPy4ryRuG0kN+amQr0RDwVn0lifFUGgev6z3OQ+fBnY/swbLUbAZXzKt9sHfKzJHR1nLTv/SCuCm49sR rsa";
}
