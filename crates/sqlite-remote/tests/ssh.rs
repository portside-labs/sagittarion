//! End to end through SSH: the in-process russh server from `sag_ssh::testing` (commands run locally with
//! `sh -c`), and optionally a real OpenSSH server named by `SAG_TEST_SSHD`.

#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use sag_core::*;
use sag_ssh::testing::{TestServer, TestServerConfig, keys};
use sag_ssh::{ConnectOverrides, HostKeyPrompt, HostKeyVerifier, SshOptions, SshSession};

struct Yes;

#[async_trait::async_trait]
impl HostKeyVerifier for Yes {
    async fn confirm(&self, _: HostKeyPrompt) -> bool {
        true
    }
}

fn have_python() -> bool {
    std::process::Command::new("python3")
        .arg("-c")
        .arg("import sqlite3")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

async fn session(host: &str, port: u16, user: &str, password: &str, store: &std::path::Path) -> Arc<SshSession> {
    let opts = SshOptions {
        config: SshConfig { host: host.into(), port, user: user.into(), ..Default::default() },
        password: Some(password.into()),
        passphrase: None,
        known_hosts: store.join("known_hosts.json"),
        verifier: Arc::new(Yes),
    };
    SshSession::connect_with(opts, ConnectOverrides { openssh_known_hosts: Some(vec![]), ..Default::default() })
        .await
        .unwrap()
}

async fn rows(d: &Arc<dyn Driver>, sql: &str) -> anyhow::Result<Vec<Vec<Value>>> {
    let run = Arc::new(Run::default());
    d.execute(sql, &ExecContext::new(run.clone(), sql)).await?;
    for o in run.outcomes() {
        if let Outcome::Rows(rs) = o {
            let s = rs.snapshot();
            return Ok((0..s.rows).map(|r| s.row_values(r)).collect());
        }
    }
    Ok(Vec::new())
}

/// The whole flow against one server: create, query, edit, metadata during a long query, cancel.
async fn exercise(ssh: Arc<SshSession>, path: &str) {
    let mut cfg = ConnectionConfig { kind: DbKind::Sqlite, path: path.into(), tunnel: true, ..Default::default() };
    cfg.set_option(opt::CREATE, "true");
    let d = sag_sqlite_remote::connect(&cfg, ssh.clone()).await.unwrap();
    assert!(d.info().label.contains(" on "));
    rows(&d, "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, name TEXT, data BLOB)").await.unwrap();
    rows(&d, "DELETE FROM t").await.unwrap();
    rows(&d, "INSERT INTO t (name, data) VALUES ('a', x'00ff'), ('b', NULL)").await.unwrap();
    assert_eq!(
        rows(&d, "SELECT id, name, data FROM t ORDER BY id").await.unwrap(),
        vec![
            vec![Value::Int(1), Value::Text("a".into()), Value::Bytes(vec![0, 255])],
            vec![Value::Int(2), Value::Text("b".into()), Value::Null],
        ]
    );
    let n = 100_000;
    let big = rows(&d, &format!("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {n}) SELECT x, hex(randomblob(16)) FROM c"))
        .await
        .unwrap();
    assert_eq!(big.len(), n);
    assert_eq!(big[n - 1][0], Value::Int(n as i64));

    let changes = vec![Change::Update {
        table: TableRef::bare("t"),
        key: vec![("id".into(), Value::Int(2))],
        values: vec![("name".into(), Value::Text("B".into()))],
    }];
    assert_eq!(d.apply(&changes).await.unwrap(), 1);
    assert_eq!(d.count(&TableRef::bare("t"), Some("name = 'B'")).await.unwrap(), Some(1));

    let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c";
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), endless);
    let d2 = d.clone();
    let task = tokio::spawn(async move { d2.execute(endless, &ctx).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let det =
        tokio::time::timeout(Duration::from_secs(5), d.table_details(&TableRef::bare("t"))).await.unwrap().unwrap();
    assert_eq!(det.primary_key, vec!["id"]);
    run.cancel.cancel();
    let r = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    assert!(r.unwrap_err().to_string().contains("Cancelled"));
    assert_eq!(rows(&d, "SELECT 1").await.unwrap(), vec![vec![Value::Int(1)]]);
    d.close().await;
}

#[tokio::test]
async fn through_the_test_server() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut cfg = TestServerConfig::new(keys::HOST_KEY, "tester", &home).unwrap();
    cfg.password = Some("pw".into());
    let server = TestServer::start(cfg).await.unwrap();
    let ssh = session("127.0.0.1", server.port(), "tester", "pw", dir.path()).await;
    let db = home.join("remote.db");
    exercise(ssh.clone(), &db.to_string_lossy()).await;
    assert!(server.execs() >= 2, "probe and helper");

    // The helper's view of a dropped connection: calls fail with a clear error instead of hanging.
    let d = sag_sqlite_remote::connect(
        &ConnectionConfig { path: db.to_string_lossy().into_owned(), ..Default::default() },
        ssh.clone(),
    )
    .await
    .unwrap();
    ssh.close().await;
    let e = tokio::time::timeout(Duration::from_secs(10), rows(&d, "SELECT 1")).await.unwrap().unwrap_err().to_string();
    assert!(e.contains("stopped") || e.contains("closed"), "{e}");

    // Errors from opening come back as they are.
    let ssh = session("127.0.0.1", server.port(), "tester", "pw", dir.path()).await;
    let cfg = ConnectionConfig { path: "/no/such/dir/x.db".into(), ..Default::default() };
    let e = sag_sqlite_remote::connect(&cfg, ssh.clone()).await.err().unwrap().to_string();
    assert!(e.contains("No such file on the remote host: /no/such/dir/x.db"), "{e}");
}

/// Against a real OpenSSH server with python3 (`SAG_TEST_SSHD=host:port`, user `sag`, password `sagpass`).
#[tokio::test]
async fn through_openssh() {
    let Ok(target) = std::env::var("SAG_TEST_SSHD") else {
        eprintln!("SAG_TEST_SSHD not set; skipping");
        return;
    };
    let (host, port) = target.rsplit_once(':').unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ssh = session(host, port.parse().unwrap(), "sag", "sagpass", dir.path()).await;
    exercise(ssh.clone(), "~/remote.db").await;
    // `~` expanded on the host.
    let d =
        sag_sqlite_remote::connect(&ConnectionConfig { path: "~/remote.db".into(), ..Default::default() }, ssh.clone())
            .await
            .unwrap();
    assert_eq!(d.info().details[0].1, "/home/sag/remote.db");
    d.close().await;
    ssh.close().await;
}
