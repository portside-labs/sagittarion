//! A lost statement connection is replaced without the user seeing an error first, where that is safe. Needs
//! `SAG_TEST_MSSQL_URL` (see `server.rs`).

use std::sync::Arc;
use std::time::Duration;

use sag_core::*;

fn config() -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_MSSQL_URL").ok().filter(|u| !u.is_empty())?;
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(&url);
    let (userinfo, hostpart) = rest.rsplit_once('@').expect("user@host in SAG_TEST_MSSQL_URL");
    let (user, pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().expect("port")),
        None => (hostport, 1433),
    };
    let mut c = ConnectionConfig::new(DbKind::SqlServer);
    c.host = host.into();
    c.port = port;
    c.user = user.into();
    c.secrets.password = Some(pass.into());
    c.database = db.into();
    Some(c)
}

async fn connect(c: &ConnectionConfig) -> Arc<dyn Driver> {
    sag_mssql::connect(c, &NetTarget::direct(c)).await.expect("connect")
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

/// Ends the session of `d` from another connection, as an administrator would.
async fn kill(d: &Arc<dyn Driver>, admin: &Arc<dyn Driver>) {
    let spid = value(d, "SELECT @@SPID").await;
    let (out, _) = run(admin, &format!("KILL {spid}")).await;
    assert!(!matches!(out.first(), Some(Outcome::Error { .. })), "{out:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
}

macro_rules! need {
    () => {
        match config() {
            Some(c) => c,
            None => {
                eprintln!("SAG_TEST_MSSQL_URL not set; skipping");
                return;
            }
        }
    };
}

/// The connection a statement runs on. Not `@@SPID`: SQL Server gives a freed session id to the next
/// connection. Reading it leaves the session without state, so a read on it may still be run again.
const CONNECTION: &str =
    "SELECT CONVERT(varchar(36), connection_id) FROM sys.dm_exec_connections WHERE session_id = @@SPID";

#[tokio::test]
async fn a_read_after_the_session_ended_runs() {
    let c = need!();
    let d = connect(&c).await;
    let admin = connect(&c).await;
    let before = value(&d, CONNECTION).await;
    kill(&d, &admin).await;
    let (out, _) = run(&d, "SELECT 42").await;
    match out.first() {
        Some(Outcome::Rows(r)) => assert_eq!(r.snapshot().cell(0, 0).to_plain(), "42"),
        other => panic!("expected rows, got {other:?}"),
    }
    assert_ne!(value(&d, CONNECTION).await, before);
}

#[tokio::test]
async fn a_lost_transaction_is_reported() {
    let c = need!();
    let d = connect(&c).await;
    let admin = connect(&c).await;
    run(&d, "BEGIN TRANSACTION").await;
    assert!(d.in_transaction());
    kill(&d, &admin).await;
    let (out, notices) = run(&d, "SELECT 1").await;
    assert!(matches!(out.first(), Some(Outcome::Error { .. })), "{out:?}");
    assert!(notices.iter().any(|n| n.contains("transaction was rolled back")), "{notices:?}");
    assert!(!d.in_transaction());
    assert_eq!(value(&d, "SELECT 2").await, "2");
}

#[tokio::test]
#[ignore = "waits out the 30 s idle check; run with --ignored"]
async fn after_a_pause_a_lost_session_is_replaced_before_a_write() {
    let c = need!();
    let d = connect(&c).await;
    let admin = connect(&c).await;
    run(&d, "IF OBJECT_ID('tempdb..##sag_reconnect') IS NOT NULL DROP TABLE ##sag_reconnect").await;
    run(&admin, "CREATE TABLE ##sag_reconnect (n int)").await;
    kill(&d, &admin).await;
    tokio::time::sleep(Duration::from_secs(31)).await;
    let (out, _) = run(&d, "INSERT INTO ##sag_reconnect VALUES (1)").await;
    assert!(matches!(out.first(), Some(Outcome::Done { .. })), "{out:?}");
    assert_eq!(value(&admin, "SELECT COUNT(*) FROM ##sag_reconnect").await, "1");
    run(&admin, "DROP TABLE ##sag_reconnect").await;
}
