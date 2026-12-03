//! End-to-end throughput check: connect the way the app does, run one query into a result set, and time
//! the stream, a sort and a search over it.
//!
//! ```sh
//! cargo run --release -p sag-connect --example bench -- postgres postgres://user:pass@host:5432/db \
//!     "select * from generate_series(1, 3000000) g, lateral (select g*2, md5(g::text), now()) x"
//! cargo run --release -p sag-connect --example bench -- sqlite /path/to/file.db "select * from big"
//! cargo run --release -p sag-connect --example bench -- duckdb :memory: "select * from range(10000000)"
//! ```
//!
//! Kinds: postgres, mysql, mariadb, clickhouse, mongodb, redis, sqlserver (URL `scheme://user:pass@host:port/db`),
//! sqlite, duckdb (path), turso (URL; token in `SAG_TURSO_TOKEN`), odbc (connection string or DSN).

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_connect::{Env, sag_ssh::TrustedOnly};
use sag_core::{ConnectionConfig, DbKind, Outcome, Run, format, run_statements};

fn config(kind: DbKind, target: &str) -> anyhow::Result<ConnectionConfig> {
    let mut c = ConnectionConfig::new(kind);
    match kind {
        DbKind::Sqlite | DbKind::DuckDb => c.path = target.into(),
        DbKind::Turso => {
            c.url = target.into();
            c.secrets.token = std::env::var("SAG_TURSO_TOKEN").ok();
        }
        DbKind::Odbc => c.url = target.into(),
        DbKind::MongoDb => c.url = target.into(),
        _ => {
            let rest = target.split_once("://").map(|(_, r)| r).unwrap_or(target);
            let (auth, hostdb) = rest.rsplit_once('@').unwrap_or(("", rest));
            let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
            let (hostport, db) = hostdb.split_once('/').unwrap_or((hostdb, ""));
            let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, ""));
            c.host = host.into();
            c.port = port.parse().unwrap_or(0);
            c.user = user.into();
            if !pass.is_empty() {
                c.secrets.password = Some(pass.into());
            }
            c.database = db.split('?').next().unwrap_or("").into();
        }
    }
    Ok(c)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [kind, target, sql] = args.as_slice() else {
        anyhow::bail!("usage: bench <kind> <url|path> <sql>");
    };
    let kind: DbKind = serde_json::from_value(serde_json::Value::String(kind.to_lowercase()))
        .map_err(|_| anyhow::anyhow!("unknown kind {kind}"))?;
    let cfg = config(kind, target)?;
    let env = Env {
        known_hosts: std::env::temp_dir().join("sag-bench-known-hosts.json"),
        verifier: Arc::new(TrustedOnly),
        ssh_profiles: Vec::new(),
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async {
        let t = Instant::now();
        let opened = sag_connect::connect(&cfg, &env).await?;
        println!("connect            {:>10}", fmt(t.elapsed()));

        let run = Arc::new(Run::new(None));
        let t = Instant::now();
        run_statements(opened.driver.clone(), vec![sql.clone()], run.clone(), None, false).await;
        let total = t.elapsed();
        let mut rs = None;
        for o in run.outcomes() {
            match o {
                Outcome::Rows(r) => rs = Some(r),
                Outcome::Error { error, .. } => anyhow::bail!("query failed: {error}"),
                Outcome::Done { .. } => {}
            }
        }
        let rs = rs.ok_or_else(|| anyhow::anyhow!("the statement returned no rows"))?;
        let rows = rs.row_count();
        let st = rs.status();
        println!("first rows         {:>10}", st.first_rows.map(fmt).unwrap_or_default());
        println!(
            "stream             {:>10}   {} rows × {} columns, {} rows/s, {}",
            fmt(total),
            format::group_digits(rows),
            rs.columns.len(),
            format::group_digits((rows as f64 / total.as_secs_f64()) as u64),
            format::bytes(rs.memory_bytes())
        );

        let snap = rs.snapshot();
        let t = Instant::now();
        let order = snap.sort_order(0, true);
        println!("sort column 0 desc {:>10}   ({} rows)", fmt(t.elapsed()), format::group_digits(order.len() as u64));
        let t = Instant::now();
        let found = snap.find_rows("99", None);
        println!(
            "search \"99\"        {:>10}   ({} matching rows)",
            fmt(t.elapsed()),
            format::group_digits(found.len() as u64)
        );
        opened.driver.close().await;
        Ok(())
    })
}

fn fmt(d: Duration) -> String {
    if d.as_secs_f64() >= 1.0 {
        format!("{:.2} s", d.as_secs_f64())
    } else {
        format!("{:.1} ms", d.as_secs_f64() * 1000.0)
    }
}
