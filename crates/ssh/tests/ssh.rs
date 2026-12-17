//! End-to-end tests against the in-process russh server (`sag_ssh::testing`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sag_core::{SshAuth, SshConfig};
use sag_ssh::hostkeys::{KnownHostEntry, KnownHostsStore, fingerprint_sha256};
use sag_ssh::testing::{TestServer, TestServerConfig, echo_server, keys};
use sag_ssh::{ConnectOverrides, HostKeyPrompt, HostKeyVerifier, SshOptions, SshSession};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Records prompts and answers with a fixed decision.
struct Recorder {
    answer: bool,
    prompts: Mutex<Vec<HostKeyPrompt>>,
}

impl Recorder {
    fn new(answer: bool) -> Arc<Self> {
        Arc::new(Recorder { answer, prompts: Mutex::new(Vec::new()) })
    }
    fn prompts(&self) -> Vec<HostKeyPrompt> {
        self.prompts.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl HostKeyVerifier for Recorder {
    async fn confirm(&self, prompt: HostKeyPrompt) -> bool {
        self.prompts.lock().unwrap().push(prompt);
        self.answer
    }
}

fn pub_blob(line: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(line.split_whitespace().nth(1).unwrap()).unwrap()
}

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Env { dir: tempfile::tempdir().unwrap() }
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn store(&self) -> PathBuf {
        self.path().join("known_hosts.json")
    }
    fn home(&self) -> PathBuf {
        let h = self.path().join("home");
        std::fs::create_dir_all(&h).unwrap();
        h
    }
    fn opts(&self, server: &TestServer, auth: SshAuth, verifier: Arc<dyn HostKeyVerifier>) -> SshOptions {
        SshOptions {
            config: SshConfig {
                host: "127.0.0.1".into(),
                port: server.port(),
                user: "tester".into(),
                auth,
                key_path: String::new(),
            },
            password: None,
            passphrase: None,
            known_hosts: self.store(),
            verifier,
        }
    }
    /// No OpenSSH known_hosts: the user's own file must not influence tests.
    fn ov(&self) -> ConnectOverrides {
        ConnectOverrides { openssh_known_hosts: Some(vec![]), ..Default::default() }
    }
}

async fn password_server(env: &Env) -> TestServer {
    let mut cfg = TestServerConfig::new(keys::HOST_KEY, "tester", env.home()).unwrap();
    cfg.password = Some("pw".into());
    TestServer::start(cfg).await.unwrap()
}

async fn connect(env: &Env, mut opts: SshOptions, overrides: ConnectOverrides) -> anyhow::Result<Arc<SshSession>> {
    if opts.password.is_none() && opts.config.auth == SshAuth::Password {
        opts.password = Some("pw".into());
    }
    let _ = env;
    SshSession::connect_with(opts, overrides).await
}

#[tokio::test]
async fn unknown_key_is_prompted_then_trusted() {
    let env = Env::new();
    let server = password_server(&env).await;
    let rec = Recorder::new(true);
    let s = connect(&env, env.opts(&server, SshAuth::Password, rec.clone()), env.ov()).await.unwrap();
    let prompts = rec.prompts();
    assert_eq!(prompts.len(), 1);
    let p = &prompts[0];
    assert_eq!(p.host, "127.0.0.1");
    assert_eq!(p.port, server.port());
    assert_eq!(p.key_type, "ssh-ed25519");
    assert_eq!(p.fingerprint, fingerprint_sha256(&pub_blob(keys::HOST_KEY_PUB)));
    assert!(!p.changed);
    assert_eq!(p.previous_fingerprint, None);
    assert_eq!(s.target(), format!("tester@127.0.0.1:{}", server.port()));
    s.close().await;

    // Saved: the second connection does not ask.
    let entries = KnownHostsStore::new(env.store()).load().await;
    assert_eq!(entries.len(), 1);
    let rec2 = Recorder::new(false);
    let s = connect(&env, env.opts(&server, SshAuth::Password, rec2.clone()), env.ov()).await.unwrap();
    assert!(rec2.prompts().is_empty());
    s.close().await;
}

#[tokio::test]
async fn changed_key_warns_and_rejection_aborts() {
    let env = Env::new();
    let server = password_server(&env).await;
    // The store remembers another key for this host and port.
    KnownHostsStore::new(env.store())
        .save(KnownHostEntry::new("127.0.0.1", server.port(), &pub_blob(keys::OTHER_HOST_KEY_PUB)))
        .await
        .unwrap();
    let rec = Recorder::new(false);
    let err = connect(&env, env.opts(&server, SshAuth::Password, rec.clone()), env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Host key rejected"), "{err:#}");
    let p = &rec.prompts()[0];
    assert!(p.changed);
    assert_eq!(p.previous_fingerprint, Some(fingerprint_sha256(&pub_blob(keys::OTHER_HOST_KEY_PUB))));

    // Accepting replaces the stored key.
    let rec = Recorder::new(true);
    connect(&env, env.opts(&server, SshAuth::Password, rec.clone()), env.ov()).await.unwrap().close().await;
    let entries = KnownHostsStore::new(env.store()).load().await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].fingerprint, fingerprint_sha256(&pub_blob(keys::HOST_KEY_PUB)));
}

#[tokio::test]
async fn openssh_known_hosts_is_the_second_source() {
    let env = Env::new();
    let server = password_server(&env).await;
    let kh = env.path().join("known_hosts");
    std::fs::write(&kh, format!("[127.0.0.1]:{} {}\n", server.port(), keys::HOST_KEY_PUB)).unwrap();
    let rec = Recorder::new(false);
    let o = ConnectOverrides { openssh_known_hosts: Some(vec![kh.clone()]), ..Default::default() };
    connect(&env, env.opts(&server, SshAuth::Password, rec.clone()), o.clone()).await.unwrap().close().await;
    assert!(rec.prompts().is_empty());
    // Never written by us.
    assert!(!env.store().exists());

    std::fs::write(&kh, format!("[127.0.0.1]:{} {}\n", server.port(), keys::OTHER_HOST_KEY_PUB)).unwrap();
    let err = connect(&env, env.opts(&server, SshAuth::Password, rec.clone()), o).await.unwrap_err();
    assert!(format!("{err:#}").contains("Host key rejected"));
    assert!(rec.prompts()[0].changed);
}

#[tokio::test]
async fn password_errors_and_keyboard_interactive() {
    let env = Env::new();
    let server = password_server(&env).await;
    let mut opts = env.opts(&server, SshAuth::Password, Recorder::new(true));
    opts.password = Some("wrong".into());
    let err = connect(&env, opts, env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Permission denied (password)"), "{err:#}");

    let mut cfg = TestServerConfig::new(keys::HOST_KEY, "tester", env.home()).unwrap();
    cfg.password = Some("pw".into());
    cfg.keyboard_interactive_only = true;
    let kbd = TestServer::start(cfg).await.unwrap();
    let s = connect(&env, env.opts(&kbd, SshAuth::Password, Recorder::new(true)), env.ov()).await.unwrap();
    let out = s.run("echo ok", Duration::from_secs(10)).await.unwrap();
    assert_eq!(out.stdout.trim(), "ok");
}

#[tokio::test]
async fn private_keys() {
    let env = Env::new();
    let mut cfg = TestServerConfig::new(keys::HOST_KEY, "tester", env.home()).unwrap();
    for k in [keys::CLIENT_KEY_PUB, keys::CLIENT_KEY_ENCRYPTED_PUB, keys::CLIENT_KEY_RSA_PUB] {
        cfg.authorized_keys.push(russh::keys::PublicKey::from_openssh(k).unwrap());
    }
    let server = TestServer::start(cfg).await.unwrap();
    let keydir = env.path().join("keys");
    std::fs::create_dir_all(&keydir).unwrap();
    let write = |name: &str, text: &str| {
        let p = keydir.join(name);
        std::fs::write(&p, text).unwrap();
        p.to_string_lossy().into_owned()
    };
    let plain = write("plain", keys::CLIENT_KEY);
    let enc = write("enc", keys::CLIENT_KEY_ENCRYPTED);
    let rsa = write("rsa", keys::CLIENT_KEY_RSA);

    let with = |path: &str, passphrase: Option<&str>| {
        let mut o = env.opts(&server, SshAuth::Key, Recorder::new(true));
        o.config.key_path = path.to_string();
        o.passphrase = passphrase.map(str::to_string);
        o
    };
    connect(&env, with(&plain, None), env.ov()).await.unwrap().close().await;
    connect(&env, with(&rsa, None), env.ov()).await.unwrap().close().await;
    let err = connect(&env, with(&enc, None), env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("is encrypted"), "{err:#}");
    let err = connect(&env, with(&enc, Some("nope")), env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("passphrase"), "{err:#}");
    connect(&env, with(&enc, Some("s3cret")), env.ov()).await.unwrap().close().await;
    let err = connect(&env, with(&keydir.join("missing").to_string_lossy(), None), env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Could not read private key"), "{err:#}");

    // No path: the default names in the ssh directory.
    let sshdir = env.path().join("dotssh");
    std::fs::create_dir_all(&sshdir).unwrap();
    std::fs::write(sshdir.join("id_ed25519"), keys::CLIENT_KEY).unwrap();
    let o = ConnectOverrides { openssh_known_hosts: Some(vec![]), ssh_dir: Some(sshdir.clone()), ..Default::default() };
    connect(&env, with("", None), o).await.unwrap().close().await;

    // A key the server does not know.
    let mut cfg = TestServerConfig::new(keys::HOST_KEY, "tester", env.home()).unwrap();
    cfg.authorized_keys.push(russh::keys::PublicKey::from_openssh(keys::CLIENT_KEY_RSA_PUB).unwrap());
    let strict = TestServer::start(cfg).await.unwrap();
    let mut o = env.opts(&strict, SshAuth::Key, Recorder::new(true));
    o.config.key_path = plain.clone();
    let err = connect(&env, o, env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Permission denied (publickey)"), "{err:#}");
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_agent() {
    use russh::keys::agent::client::AgentClient;
    let env = Env::new();
    let mut cfg = TestServerConfig::new(keys::HOST_KEY, "tester", env.home()).unwrap();
    cfg.authorized_keys.push(russh::keys::PublicKey::from_openssh(keys::CLIENT_KEY_PUB).unwrap());
    let server = TestServer::start(cfg).await.unwrap();

    // A russh agent on a Unix socket holding the client key.
    let sock = env.path().join("agent.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let stream = futures::stream::unfold(listener, |l| async move {
        let r = l.accept().await.map(|(s, _)| s);
        Some((r, l))
    });
    tokio::spawn(russh::keys::agent::server::serve(Box::pin(stream), ()));
    let mut client = AgentClient::connect_uds(&sock).await.unwrap();
    client.add_identity(&russh::keys::PrivateKey::from_openssh(keys::CLIENT_KEY).unwrap(), &[]).await.unwrap();

    let o = ConnectOverrides { openssh_known_hosts: Some(vec![]), agent: Some(sock.clone()), ..Default::default() };
    let s = connect(&env, env.opts(&server, SshAuth::Agent, Recorder::new(true)), o).await.unwrap();
    assert!(!s.is_closed());
    s.close().await;

    let o = ConnectOverrides {
        openssh_known_hosts: Some(vec![]),
        agent: Some(env.path().join("no-agent.sock")),
        ..Default::default()
    };
    let err = connect(&env, env.opts(&server, SshAuth::Agent, Recorder::new(true)), o).await.unwrap_err();
    assert!(format!("{err:#}").contains("SSH agent"), "{err:#}");
}

#[cfg(unix)]
#[tokio::test]
async fn exec_streams_and_exit_status() {
    let env = Env::new();
    let server = password_server(&env).await;
    let s = connect(&env, env.opts(&server, SshAuth::Password, Recorder::new(true)), env.ov()).await.unwrap();

    let out = s.run("echo hello; echo oops >&2; exit 3", Duration::from_secs(10)).await.unwrap();
    assert_eq!(out.stdout, "hello\n");
    assert_eq!(out.stderr.trim(), "oops");
    assert_eq!(out.code, Some(3));

    // stdin is piped through.
    let mut p = s.exec("cat").await.unwrap();
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let writer = {
        let data = payload.clone();
        let mut stdin = p.stdin;
        tokio::spawn(async move {
            stdin.write_all(&data).await.unwrap();
            stdin.shutdown().await.unwrap();
        })
    };
    let mut got = Vec::new();
    p.stdout.read_to_end(&mut got).await.unwrap();
    writer.await.unwrap();
    assert_eq!(got.len(), payload.len());
    assert!(got == payload);
    assert_eq!(p.status.wait().await, sag_ssh::ExitState::Exited(0));
    assert_eq!(server.execs(), 2);
    s.close().await;
    assert!(s.is_closed());
    let err = s.exec("true").await.err().unwrap();
    assert!(format!("{err:#}").contains("closed"), "{err:#}");
}

#[tokio::test]
async fn tunnels_forward_many_connections_and_clean_up() {
    let env = Env::new();
    let server = password_server(&env).await;
    let (echo, _stop) = echo_server().await.unwrap();
    let s = connect(&env, env.opts(&server, SshAuth::Password, Recorder::new(true)), env.ov()).await.unwrap();
    let tunnel = s.forward("127.0.0.1", echo.port()).await.unwrap();
    assert!(tunnel.local_addr.ip().is_loopback());

    let mut tasks = Vec::new();
    for i in 0..40u32 {
        let addr = tunnel.local_addr;
        tasks.push(tokio::spawn(async move {
            let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
            let data: Vec<u8> = (0..64 * 1024u32).map(|j| ((i + j) % 256) as u8).collect();
            let (mut r, mut w) = c.split();
            let send = async {
                w.write_all(&data).await.unwrap();
            };
            let mut back = vec![0u8; data.len()];
            let recv = async {
                r.read_exact(&mut back).await.unwrap();
            };
            tokio::join!(send, recv);
            assert!(back == data);
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(tunnel.total_connections(), 40);
    assert_eq!(server.forwards(), 40);

    // An open connection is closed when the tunnel goes.
    let mut held = tokio::net::TcpStream::connect(tunnel.local_addr).await.unwrap();
    held.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    held.read_exact(&mut buf).await.unwrap();
    let addr = tunnel.local_addr;
    drop(tunnel);
    let n = tokio::time::timeout(Duration::from_secs(5), held.read(&mut buf)).await.unwrap().unwrap_or(0);
    assert_eq!(n, 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    for _ in 0..50 {
        if server.active_forwards() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(server.active_forwards(), 0);

    // A destination the server cannot reach: the local connection is closed and the reason kept.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let t = s.forward("127.0.0.1", dead).await.unwrap();
    let mut c = tokio::net::TcpStream::connect(t.local_addr).await.unwrap();
    let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf)).await.unwrap().unwrap_or(0);
    assert_eq!(n, 0);
    assert!(t.last_error().unwrap_or_default().contains("could not open a connection"), "{:?}", t.last_error());
    s.close().await;
}

/// One round trip through `addr`.
async fn echo_once(addr: std::net::SocketAddr) -> anyhow::Result<()> {
    let mut c = tokio::net::TcpStream::connect(addr).await?;
    c.write_all(b"ping").await?;
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), c.read_exact(&mut buf)).await??;
    anyhow::ensure!(&buf == b"ping", "echoed {buf:?}");
    Ok(())
}

async fn wait_closed(s: &SshSession) {
    for _ in 0..100 {
        if s.is_closed() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the session did not notice the dropped connection");
}

#[tokio::test]
async fn reconnecting_tunnel_survives_a_dropped_connection() {
    let env = Env::new();
    let server = password_server(&env).await;
    let (echo, _stop) = echo_server().await.unwrap();
    let mut opts = env.opts(&server, SshAuth::Password, Recorder::new(true));
    opts.password = Some("pw".into());
    let s = connect(&env, opts.clone(), env.ov()).await.unwrap();
    let tunnel = s.forward_reconnecting_with("127.0.0.1", echo.port(), opts, env.ov()).await.unwrap();
    echo_once(tunnel.local_addr).await.unwrap();
    assert_eq!(server.connections(), 1);

    // The SSH connection drops: the next connection to the same local port makes a new one.
    server.drop_connections();
    wait_closed(&s).await;
    echo_once(tunnel.local_addr).await.unwrap();
    assert_eq!(tunnel.reconnects(), 1);
    assert_eq!(server.connections(), 2);
    assert!(!tunnel.session().is_closed());
    assert!(tunnel.last_error().is_none(), "{:?}", tunnel.last_error());

    // Several connections at once after a drop share one new SSH connection.
    server.drop_connections();
    wait_closed(&tunnel.session()).await;
    let addr = tunnel.local_addr;
    let tasks: Vec<_> = (0..8).map(|_| tokio::spawn(echo_once(addr))).collect();
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    assert_eq!(tunnel.reconnects(), 2);
    assert_eq!(server.connections(), 3);

    // When reconnecting fails, the reason is kept for the driver's error message.
    let session = tunnel.session();
    server.drop_connections();
    wait_closed(&session).await;
    server.stop();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 4];
    let n = tokio::time::timeout(Duration::from_secs(20), c.read(&mut buf)).await.unwrap().unwrap_or(0);
    assert_eq!(n, 0);
    assert!(tunnel.last_error().unwrap_or_default().contains("connecting again failed"), "{:?}", tunnel.last_error());
}

#[tokio::test]
async fn plain_tunnel_closes_with_its_session() {
    let env = Env::new();
    let server = password_server(&env).await;
    let (echo, _stop) = echo_server().await.unwrap();
    let s = connect(&env, env.opts(&server, SshAuth::Password, Recorder::new(true)), env.ov()).await.unwrap();
    let tunnel = s.forward("127.0.0.1", echo.port()).await.unwrap();
    server.drop_connections();
    wait_closed(&s).await;
    assert!(echo_once(tunnel.local_addr).await.is_err());
    assert_eq!(tunnel.reconnects(), 0);
    assert_eq!(server.connections(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn sftp_listing() {
    let env = Env::new();
    let home = env.home();
    std::fs::create_dir_all(home.join("b_dir")).unwrap();
    std::fs::create_dir_all(home.join("A_dir")).unwrap();
    std::fs::write(home.join("z.db"), b"12345").unwrap();
    std::fs::write(home.join("a.txt"), b"x").unwrap();
    std::os::unix::fs::symlink(home.join("b_dir"), home.join("link_to_dir")).unwrap();
    std::os::unix::fs::symlink(home.join("gone"), home.join("dangling")).unwrap();
    let server = password_server(&env).await;
    let s = connect(&env, env.opts(&server, SshAuth::Password, Recorder::new(true)), env.ov()).await.unwrap();

    let canon_home = std::fs::canonicalize(&home).unwrap().to_string_lossy().into_owned();
    assert_eq!(s.home_dir().await.as_deref(), Some(canon_home.as_str()));
    let l = s.read_dir("~").await.unwrap();
    assert_eq!(l.path, canon_home);
    let names: Vec<&str> = l.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["A_dir", "b_dir", "link_to_dir", "a.txt", "dangling", "z.db"]);
    let link = l.entries.iter().find(|e| e.name == "link_to_dir").unwrap();
    assert!(link.is_dir && link.is_symlink);
    let db = l.entries.iter().find(|e| e.name == "z.db").unwrap();
    assert_eq!(db.size, 5);
    assert_eq!(db.path, format!("{canon_home}/z.db"));
    assert!(db.mtime.unwrap() > 1_600_000_000);
    assert_eq!(l.parent.as_deref(), Some(Path::new(&canon_home).parent().unwrap().to_str().unwrap()));

    let sub = s.read_dir("~/b_dir").await.unwrap();
    assert!(sub.path.ends_with("/b_dir") && sub.entries.is_empty());
    let root = s.read_dir("/").await.unwrap();
    assert_eq!(root.parent, None);
    let err = s.read_dir("~/nope").await.unwrap_err();
    assert!(format!("{err:#}").contains("No such file"), "{err:#}");
    s.close().await;
}

#[tokio::test]
async fn connection_errors_are_clear() {
    let env = Env::new();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut o = SshOptions {
        config: SshConfig { host: "127.0.0.1".into(), port, user: "u".into(), ..Default::default() },
        password: Some("x".into()),
        passphrase: None,
        known_hosts: env.store(),
        verifier: Recorder::new(true),
    };
    let err = SshSession::connect(o.clone()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Connection refused"), "{err:#}");
    o.config.host = "no-such-host.invalid".into();
    let err = SshSession::connect(o.clone()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Host not found"), "{err:#}");

    // Something that is not an SSH server.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        }
    });
    o.config.host = "127.0.0.1".into();
    o.config.port = port;
    let err = SshSession::connect(o).await.unwrap_err();
    assert!(format!("{err:#}").to_lowercase().contains("ssh"), "{err:#}");
}

/// Against a real OpenSSH server, when `SAG_TEST_SSHD=host:port` names one with user `sag`, password
/// `sagpass`, and `keys::CLIENT_KEY_PUB` and `keys::CLIENT_KEY_RSA_PUB` in its authorized_keys
/// (an Alpine container with openssh and python3 was used).
#[tokio::test]
async fn real_openssh_server() {
    let Ok(target) = std::env::var("SAG_TEST_SSHD") else {
        eprintln!("SAG_TEST_SSHD not set; skipping");
        return;
    };
    let (host, port) = target.rsplit_once(':').unwrap();
    let env = Env::new();
    let rec = Recorder::new(true);
    let opts = SshOptions {
        config: SshConfig { host: host.into(), port: port.parse().unwrap(), user: "sag".into(), ..Default::default() },
        password: Some("sagpass".into()),
        passphrase: None,
        known_hosts: env.store(),
        verifier: rec.clone(),
    };
    let s = SshSession::connect_with(opts.clone(), env.ov()).await.unwrap();
    assert_eq!(rec.prompts().len(), 1);
    let out = s.run("echo $HOME; echo err >&2; exit 7", Duration::from_secs(10)).await.unwrap();
    assert_eq!(out.stdout.trim(), "/home/sag");
    assert_eq!(out.code, Some(7));
    assert_eq!(s.home_dir().await.as_deref(), Some("/home/sag"));
    let l = s.read_dir("/").await.unwrap();
    assert!(l.entries.iter().any(|e| e.name == "etc" && e.is_dir));
    assert_eq!(l.parent, None);
    // Forward to the server's own SSH port and read its banner.
    let t = s.forward("127.0.0.1", 22).await.unwrap();
    let mut c = tokio::net::TcpStream::connect(t.local_addr).await.unwrap();
    let mut buf = [0u8; 8];
    c.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"SSH-2.0-");
    s.close().await;

    let keydir = env.path().join("keys");
    std::fs::create_dir_all(&keydir).unwrap();
    for (name, key) in [("ed", keys::CLIENT_KEY), ("rsa", keys::CLIENT_KEY_RSA)] {
        let path = keydir.join(name);
        std::fs::write(&path, key).unwrap();
        let mut k = opts.clone();
        k.password = None;
        k.config.auth = SshAuth::Key;
        k.config.key_path = path.to_string_lossy().into_owned();
        let s = SshSession::connect_with(k, env.ov()).await.unwrap();
        assert_eq!(s.run("whoami", Duration::from_secs(10)).await.unwrap().stdout.trim(), "sag");
        s.close().await;
    }

    let mut bad = opts.clone();
    bad.password = Some("nope".into());
    let err = SshSession::connect_with(bad, env.ov()).await.unwrap_err();
    assert!(format!("{err:#}").contains("Permission denied (password)"), "{err:#}");
}
