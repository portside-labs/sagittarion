//! A lost connection is replaced without the user seeing an error first. Needs `SAG_TEST_PG` (see `live.rs`).
//!
//! The connection is lost three ways: the server ends the session (an administrator, an idle timeout), a
//! proxy in between drops it while idle (the server side closing), and the proxy drops it when the next request
//! arrives (the connection dying under a statement).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sag_core::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

fn config() -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_PG").ok()?;
    let rest = url.strip_prefix("postgres://").or_else(|| url.strip_prefix("postgresql://"))?;
    let (auth, hostdb) = rest.split_once('@')?;
    let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = hostdb.split_once('/').unwrap_or((hostdb, "postgres"));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "5432"));
    let mut c = ConnectionConfig::new(DbKind::Postgres);
    c.host = host.into();
    c.port = port.parse().ok()?;
    c.user = user.into();
    c.database = db.into();
    c.secrets.password = Some(pass.into());
    c.tls.mode = SslMode::Disable;
    Some(c)
}

async fn connect(c: &ConnectionConfig) -> Arc<dyn Driver> {
    sag_postgres::connect(c, &NetTarget::direct(c)).await.expect("connect")
}

/// Runs `sql`; returns the outcomes and the notices.
async fn run(d: &Arc<dyn Driver>, sql: &str) -> (Vec<Outcome>, Vec<String>) {
    let run = Arc::new(Run::new(None));
    run_statements(d.clone(), vec![sql.to_string()], run.clone(), None, false).await;
    (run.outcomes(), run.notices())
}

/// The first cell of the result of `sql`, as text; panics on an error.
async fn value(d: &Arc<dyn Driver>, sql: &str) -> String {
    let (out, _) = run(d, sql).await;
    match out.first() {
        Some(Outcome::Rows(r)) => r.snapshot().cell(0, 0).to_plain(),
        other => panic!("{sql}: expected rows, got {other:?}"),
    }
}

fn error(out: &[Outcome]) -> &str {
    match out.first() {
        Some(Outcome::Error { error, .. }) => error,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn reconnected(notices: &[String]) -> bool {
    notices.iter().any(|n| n.contains("connected again"))
}

macro_rules! need {
    () => {
        match config() {
            Some(c) => c,
            None => {
                eprintln!("SAG_TEST_PG not set; skipping");
                return;
            }
        }
    };
}

#[tokio::test]
async fn server_ends_the_idle_session() {
    let c = need!();
    let d = connect(&c).await;
    let admin = connect(&c).await;
    run(&d, "SET application_name = 'sag-before'").await;
    let pid = value(&d, "SELECT pg_backend_pid()").await;
    value(&admin, &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The next statement runs, on a new session, and says so.
    let (out, notices) = run(&d, "SELECT 42").await;
    assert!(matches!(out.first(), Some(Outcome::Rows(_))), "{out:?}");
    assert!(reconnected(&notices), "{notices:?}");
    assert_ne!(value(&d, "SELECT pg_backend_pid()").await, pid);
    assert_ne!(value(&d, "SHOW application_name").await, "sag-before");

    // A write after the session ended is applied once.
    run(&d, "CREATE TABLE IF NOT EXISTS sag_reconnect_once (n int)").await;
    run(&d, "TRUNCATE sag_reconnect_once").await;
    let pid = value(&d, "SELECT pg_backend_pid()").await;
    value(&admin, &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (out, notices) = run(&d, "INSERT INTO sag_reconnect_once VALUES (1)").await;
    assert!(matches!(out.first(), Some(Outcome::Done { .. })), "{out:?}");
    assert!(reconnected(&notices), "{notices:?}");
    assert_eq!(value(&d, "SELECT count(*) FROM sag_reconnect_once").await, "1");
    run(&d, "DROP TABLE sag_reconnect_once").await;
}

#[tokio::test]
async fn a_lost_transaction_is_an_error_once() {
    let c = need!();
    let d = connect(&c).await;
    let admin = connect(&c).await;
    run(&d, "BEGIN").await;
    assert!(d.in_transaction());
    let pid = value(&d, "SELECT pg_backend_pid()").await;
    value(&admin, &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // What was meant for the transaction does not run outside it.
    let (out, _) = run(&d, "SELECT 1").await;
    assert!(error(&out).contains("open transaction"), "{out:?}");
    assert!(!d.in_transaction());
    // After that, statements run again.
    assert_eq!(value(&d, "SELECT 2").await, "2");
}

#[tokio::test]
async fn lost_settings_are_an_error_once() {
    let c = need!();
    let d = connect(&c).await;
    let admin = connect(&c).await;
    run(&admin, "DROP SCHEMA IF EXISTS sag_reconnect_s CASCADE").await;
    run(&admin, "CREATE SCHEMA sag_reconnect_s").await;
    run(&admin, "CREATE TABLE sag_reconnect_s.t (n int)").await;
    run(&d, "SET search_path = sag_reconnect_s").await;
    assert_eq!(value(&d, "SHOW search_path").await, "sag_reconnect_s");
    let pid = value(&d, "SELECT pg_backend_pid()").await;
    value(&admin, &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // A write meant for sag_reconnect_s.t does not run in a new session, which would look for t elsewhere.
    let (out, _) = run(&d, "INSERT INTO t VALUES (1)").await;
    let e = error(&out);
    assert!(e.contains("search_path") && e.contains("did not run"), "{e}");
    // Once: the next statement runs, in the new session, with the server's search_path.
    assert_ne!(value(&d, "SHOW search_path").await, "sag_reconnect_s");
    run(&d, "SET search_path = sag_reconnect_s").await;
    let (out, _) = run(&d, "INSERT INTO t VALUES (1)").await;
    assert!(matches!(out.first(), Some(Outcome::Done { .. })), "{out:?}");
    assert_eq!(value(&admin, "SELECT count(*) FROM sag_reconnect_s.t").await, "1");

    // DISCARD ALL leaves nothing to lose: the next lost session is replaced without an error.
    run(&d, "DISCARD ALL").await;
    let pid = value(&d, "SELECT pg_backend_pid()").await;
    value(&admin, &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (out, notices) = run(&d, "SELECT 1").await;
    assert!(matches!(out.first(), Some(Outcome::Rows(_))), "{out:?}");
    assert!(reconnected(&notices), "{notices:?}");
    run(&admin, "DROP SCHEMA sag_reconnect_s CASCADE").await;
}

#[tokio::test]
async fn an_abandoned_statement_keeps_the_session() {
    let c = need!();
    let d = connect(&c).await;
    run(&d, "SET application_name = 'sag-kept'").await;
    let pid = value(&d, "SELECT pg_backend_pid()").await;
    // The app drops a statement's future when it does not stop within a grace period after a cancel.
    let ctx = ExecContext::new(Arc::new(Run::new(None)), "SELECT pg_sleep(30)");
    let gave_up = tokio::time::timeout(Duration::from_millis(300), d.execute("SELECT pg_sleep(30)", &ctx)).await;
    assert!(gave_up.is_err());

    let t0 = Instant::now();
    let (out, notices) = run(&d, "SHOW application_name").await;
    assert!(t0.elapsed() < Duration::from_secs(5), "took {:?}", t0.elapsed());
    assert!(!reconnected(&notices), "{notices:?}");
    match out.first() {
        Some(Outcome::Rows(r)) => assert_eq!(r.snapshot().cell(0, 0).to_plain(), "sag-kept"),
        other => panic!("expected rows, got {other:?}"),
    }
    assert_eq!(value(&d, "SELECT pg_backend_pid()").await, pid);
}

/// A TCP proxy to the server that can drop its connections.
struct Proxy {
    port: u16,
    /// Bumped to drop every connection open now, as if the server side had closed it.
    drop_all: watch::Sender<u64>,
    /// Drops the next connection that sends something, without passing it on.
    drop_on_send: Arc<AtomicBool>,
    /// Bumped to make every connection open now go silent, as one does whose far end vanished without a word
    /// (the computer slept, a router forgot it): nothing is passed on and nothing is closed.
    silence_all: watch::Sender<u64>,
}

impl Proxy {
    async fn start(server: String) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (drop_all, rx) = watch::channel(0u64);
        let (silence_all, silence_rx) = watch::channel(0u64);
        let drop_on_send = Arc::new(AtomicBool::new(false));
        let on_send = drop_on_send.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(&server).await.unwrap();
                tokio::spawn(pipe(client, server, rx.clone(), silence_rx.clone(), on_send.clone()));
            }
        });
        Proxy { port, drop_all, drop_on_send, silence_all }
    }
}

async fn pipe(
    client: TcpStream,
    server: TcpStream,
    mut drop_all: watch::Receiver<u64>,
    mut silence: watch::Receiver<u64>,
    on_send: Arc<AtomicBool>,
) {
    drop_all.mark_unchanged();
    silence.mark_unchanged();
    let (mut cr, mut cw) = client.into_split();
    let (mut sr, mut sw) = server.into_split();
    let (mut up, mut down) = ([0u8; 16384], [0u8; 16384]);
    loop {
        tokio::select! {
            n = cr.read(&mut up) => match n {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if on_send.swap(false, Ordering::AcqRel) {
                        return;
                    }
                    if sw.write_all(&up[..n]).await.is_err() {
                        return;
                    }
                }
            },
            n = sr.read(&mut down) => match n {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if cw.write_all(&down[..n]).await.is_err() {
                        return;
                    }
                }
            },
            _ = drop_all.changed() => return,
            _ = silence.changed() => break,
        }
    }
    // Silent: keep both connections open, and never pass anything on again.
    let _open = (cr, cw, sr, sw);
    std::future::pending::<()>().await;
}

#[tokio::test]
async fn a_dropped_connection_is_replaced() {
    let c = need!();
    let proxy = Proxy::start(format!("{}:{}", c.host, c.port)).await;
    let mut via = c.clone();
    via.host = "127.0.0.1".into();
    via.port = proxy.port;
    let d = connect(&via).await;
    assert_eq!(value(&d, "SELECT 1").await, "1");

    // Dropped while idle: noticed before the next statement goes out.
    proxy.drop_all.send_modify(|g| *g += 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (out, notices) = run(&d, "SELECT 2").await;
    assert!(matches!(out.first(), Some(Outcome::Rows(_))), "{out:?}");
    assert!(reconnected(&notices), "{notices:?}");

    // Dropped under a statement that reads: sent again on a new connection.
    proxy.drop_on_send.store(true, Ordering::Release);
    let (out, notices) = run(&d, "SELECT 3").await;
    match out.first() {
        Some(Outcome::Rows(r)) => assert_eq!(r.snapshot().cell(0, 0).to_plain(), "3"),
        other => panic!("expected rows, got {other:?}"),
    }
    assert!(reconnected(&notices), "{notices:?}");

    // Dropped under a statement that writes: it may have run, so it is not sent again, and the error says so.
    proxy.drop_on_send.store(true, Ordering::Release);
    let (out, _) = run(&d, "CREATE TEMP TABLE sag_reconnect_tmp (n int)").await;
    assert!(error(&out).contains("may or may not have taken effect"), "{out:?}");
    // The next statement reconnects.
    let (out, notices) = run(&d, "SELECT 4").await;
    assert!(matches!(out.first(), Some(Outcome::Rows(_))), "{out:?}");
    assert!(reconnected(&notices), "{notices:?}");

    // Dropped under a statement that writes, in a session with a setting: the error says it went too, once.
    run(&d, "SET TIME ZONE 'Asia/Tokyo'").await;
    proxy.drop_on_send.store(true, Ordering::Release);
    let (out, _) = run(&d, "CREATE TEMP TABLE sag_reconnect_tz (n int)").await;
    let e = error(&out);
    assert!(e.contains("may or may not have taken effect") && e.contains("time zone went with it"), "{e}");
    let (out, notices) = run(&d, "SELECT 5").await;
    assert!(matches!(out.first(), Some(Outcome::Rows(_))), "{out:?}");
    assert!(reconnected(&notices), "{notices:?}");

    // Under one that reads: not sent again, since without the setting it could return something else.
    run(&d, "SET TIME ZONE 'Asia/Tokyo'").await;
    proxy.drop_on_send.store(true, Ordering::Release);
    let (out, _) = run(&d, "SELECT now()::text").await;
    let e = error(&out);
    assert!(e.contains("time zone") && e.contains("did not run"), "{e}");
    assert_ne!(value(&d, "SHOW TimeZone").await, "Asia/Tokyo");
}

#[tokio::test]
#[ignore = "waits out the 30 s idle check; run with --ignored"]
async fn a_silent_connection_is_noticed_after_a_pause() {
    let c = need!();
    let proxy = Proxy::start(format!("{}:{}", c.host, c.port)).await;
    let mut via = c.clone();
    via.host = "127.0.0.1".into();
    via.port = proxy.port;
    let d = connect(&via).await;
    assert_eq!(value(&d, "SELECT 1").await, "1");

    proxy.silence_all.send_modify(|g| *g += 1);
    tokio::time::sleep(Duration::from_secs(31)).await;
    // Without the ping the statement would wait on the silent connection until TCP gave up, minutes later.
    let t0 = Instant::now();
    let (out, notices) = run(&d, "SELECT 5").await;
    assert!(t0.elapsed() < Duration::from_secs(10), "took {:?}", t0.elapsed());
    match out.first() {
        Some(Outcome::Rows(r)) => assert_eq!(r.snapshot().cell(0, 0).to_plain(), "5"),
        other => panic!("expected rows, got {other:?}"),
    }
    assert!(reconnected(&notices), "{notices:?}");
}
