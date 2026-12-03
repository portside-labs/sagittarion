//! TLS modes and standalone servers (no transactions).
//!
//! * `SAG_TEST_MONGO_TLS_PORT` + `SAG_TEST_MONGO_TLS_CA`: a mongod on `localhost:<port>` with `requireTLS`
//!   and a certificate for `localhost` and `mongo.test`, signed by the CA file.
//! * `SAG_TEST_MONGO_STANDALONE_URL`: a standalone mongod.
//!
//! Without them the tests pass without doing anything.

use std::sync::Arc;

use sag_core::{
    Change, ConnectionConfig, DbKind, Driver, ExecContext, NetTarget, Outcome, Run, SslMode, TableRef, Value,
};

fn tls_env() -> Option<(u16, String)> {
    let port = std::env::var("SAG_TEST_MONGO_TLS_PORT").ok()?.parse().ok()?;
    let ca = std::env::var("SAG_TEST_MONGO_TLS_CA").ok()?;
    Some((port, ca))
}

fn fields(host: &str, port: u16, mode: SslMode, ca: &str) -> ConnectionConfig {
    let mut c = ConnectionConfig::new(DbKind::MongoDb);
    c.host = host.into();
    c.port = port;
    c.database = "sagtest_tls".into();
    c.tls.mode = mode;
    c.tls.ca_cert = ca.into();
    c
}

async fn ping(d: &Arc<dyn Driver>) -> String {
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "");
    d.execute("db.runCommand({ping: 1})", &ctx).await.unwrap();
    for o in run.outcomes() {
        if let Outcome::Rows(rs) = o {
            return rs.snapshot().cell(0, 1).to_plain();
        }
    }
    String::new()
}

async fn try_connect(c: &ConnectionConfig, t: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    tokio::time::timeout(std::time::Duration::from_secs(40), sag_mongodb::connect(c, t))
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))?
}

#[tokio::test]
async fn tls_modes() {
    let Some((port, ca)) = tls_env() else { return };
    let direct = |c: &ConnectionConfig| NetTarget::direct(c);

    // Require: encrypted, certificate not checked.
    let c = fields("localhost", port, SslMode::Require, "");
    let d = try_connect(&c, &direct(&c)).await.expect("require");
    assert_eq!(ping(&d).await, "1.0");
    assert!(d.info().details.iter().any(|(k, v)| k == "TLS" && v == "rustls"));

    // Prefer: the server speaks TLS, so it is used.
    let c = fields("localhost", port, SslMode::Prefer, "");
    try_connect(&c, &direct(&c)).await.expect("prefer");

    // Disable against a TLS-only server fails.
    let c = fields("localhost", port, SslMode::Disable, "");
    let t0 = std::time::Instant::now();
    let e = try_connect(&c, &direct(&c)).await.err().expect("plain against TLS");
    println!("disable: {e:#} after {:?}", t0.elapsed());

    // Verify full with the CA and the right name.
    let c = fields("localhost", port, SslMode::VerifyFull, &ca);
    try_connect(&c, &direct(&c)).await.expect("verify-full");

    // Verify full with a name the certificate does not hold.
    let c = fields("127.0.0.1", port, SslMode::VerifyFull, &ca);
    let t0 = std::time::Instant::now();
    let e = try_connect(&c, &direct(&c)).await.err().expect("verify-full must check the host name");
    println!("verify-full mismatch: {e:#} after {:?}", t0.elapsed());

    // Verify CA: same address, only the chain is checked (local forwarder).
    let c = fields("127.0.0.1", port, SslMode::VerifyCa, &ca);
    let d = try_connect(&c, &direct(&c)).await.expect("verify-ca");
    assert_eq!(ping(&d).await, "1.0");
    assert!(d.info().details.iter().any(|(k, v)| k == "TLS" && v.contains("forwarder")));

    // Verify CA without the CA file: the self-signed chain is not trusted.
    let c = fields("127.0.0.1", port, SslMode::VerifyCa, "");
    let e = try_connect(&c, &direct(&c)).await.err().expect("untrusted chain");
    assert!(format!("{e:#}").contains("TLS handshake"), "{e:#}");

    // Through a tunnel: dial 127.0.0.1, verify and send SNI for the real host name.
    let c = fields("mongo.test", port, SslMode::VerifyFull, &ca);
    let t = NetTarget { host: "127.0.0.1".into(), port, tls_host: "mongo.test".into() };
    let d = try_connect(&c, &t).await.expect("tunneled verify-full");
    assert_eq!(ping(&d).await, "1.0");

    // A connection string asking for TLS, with the CA from the settings.
    let mut c = fields("", port, SslMode::Prefer, &ca);
    c.url = format!("mongodb://localhost:{port}/?tls=true");
    let d = try_connect(&c, &direct(&c)).await.expect("url tls");
    assert_eq!(ping(&d).await, "1.0");

    // The same string through a tunnel.
    let mut c = fields("mongo.test", port, SslMode::Prefer, &ca);
    c.url = format!("mongodb://mongo.test:{port}/?tls=true");
    let t = NetTarget { host: "127.0.0.1".into(), port, tls_host: "mongo.test".into() };
    let d = try_connect(&c, &t).await.expect("tunneled url tls");
    assert_eq!(ping(&d).await, "1.0");
}

#[tokio::test]
async fn standalone_applies_without_transactions() {
    let Ok(url) = std::env::var("SAG_TEST_MONGO_STANDALONE_URL") else { return };
    let mut c = ConnectionConfig::new(DbKind::MongoDb);
    c.url = url;
    c.database = "sagtest_standalone".into();
    let d = sag_mongodb::connect(&c, &NetTarget::direct(&c)).await.unwrap();
    assert!(d.info().details.iter().any(|(k, v)| k == "Topology" && v == "Standalone"));
    let run_cmd = |cmd: &'static str| {
        let d = d.clone();
        async move {
            let run = Arc::new(Run::default());
            let ctx = ExecContext::new(run.clone(), cmd);
            d.execute(cmd, &ctx).await.unwrap();
            run
        }
    };
    run_cmd("db.dropDatabase()").await;
    run_cmd("db.c.insertMany([{_id: 1, n: 1}, {_id: 2, n: 2}])").await;
    let table = TableRef::new(Some("sagtest_standalone"), "c");
    let key = |i: i64| vec![("_id".to_string(), Value::Int(i))];
    let applied = d
        .apply(&[
            Change::Update { table: table.clone(), key: key(1), values: vec![("n".into(), Value::Int(10))] },
            Change::Insert {
                table: table.clone(),
                values: vec![("_id".into(), Value::Int(3)), ("n".into(), Value::Int(3))],
            },
            Change::Delete { table: table.clone(), key: key(2) },
        ])
        .await
        .unwrap();
    assert_eq!(applied, 3);
    // A missing row is found before anything is written.
    let e = d
        .apply(&[
            Change::Update { table: table.clone(), key: key(1), values: vec![("n".into(), Value::Int(99))] },
            Change::Delete { table: table.clone(), key: key(42) },
        ])
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("nothing was saved"), "{e:#}");
    let run = run_cmd("db.c.find({}, {_id: 0, n: 1}).sort({n: 1})").await;
    let Outcome::Rows(rs) = run.outcomes().into_iter().next().unwrap() else { panic!() };
    let snap = rs.snapshot();
    assert_eq!((snap.cell(0, 0).to_plain(), snap.cell(1, 0).to_plain()), ("3".into(), "10".into()));
    run_cmd("db.dropDatabase()").await;
}
