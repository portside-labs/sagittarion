//! Integration tests against a real server. Set `SAG_TEST_REDIS_URL` (e.g. `redis://127.0.0.1:6379/0`,
//! optionally `redis://:password@host:port/db`); without it every test passes without doing anything.
//!
//! The tests use databases 12–15 and flush some of them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::{
    BrowseRequest, Cell, ConnectionConfig, DbKind, Driver, ExecContext, ListRequest, NetTarget, ObjectKind, Outcome,
    Run, TableRef,
};

fn config() -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_REDIS_URL").ok()?;
    let rest = url.strip_prefix("redis://")?;
    let mut c = ConnectionConfig::new(DbKind::Redis);
    let (auth, hostpart) = match rest.rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, rest),
    };
    if let Some(a) = auth {
        let (u, p) = a.split_once(':').unwrap_or(("", a));
        c.user = u.to_string();
        c.secrets.password = Some(p.to_string());
    }
    let (hp, db) = hostpart.split_once('/').unwrap_or((hostpart, "0"));
    let (h, p) = hp.split_once(':').unwrap_or((hp, "6379"));
    c.host = h.to_string();
    c.port = p.parse().unwrap();
    c.database = db.to_string();
    Some(c)
}

async fn open(db: &str, read_only: bool) -> Option<Arc<dyn Driver>> {
    let mut c = config()?;
    c.database = db.to_string();
    c.read_only = read_only;
    let t = NetTarget::direct(&c);
    Some(sag_redis::connect(&c, &t).await.expect("connect"))
}

struct Res {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn cell_text(c: Cell<'_>) -> String {
    match c {
        Cell::Null => "NULL".into(),
        other => other.to_plain(),
    }
}

fn first_rows(run: &Run) -> Option<Res> {
    for o in run.outcomes() {
        if let Outcome::Rows(rs) = o {
            let snap = rs.snapshot();
            let mut rows = Vec::new();
            snap.for_each_row(|_, b, r| rows.push((0..b.columns.len()).map(|c| cell_text(b.cell(r, c))).collect()));
            return Some(Res { columns: rs.columns.iter().map(|c| c.name.clone()).collect(), rows });
        }
    }
    None
}

async fn exec(d: &Arc<dyn Driver>, cmd: &str) -> anyhow::Result<Res> {
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), cmd);
    d.execute(cmd, &ctx).await?;
    Ok(first_rows(&run).unwrap_or(Res { columns: vec![], rows: vec![] }))
}

async fn value(d: &Arc<dyn Driver>, cmd: &str) -> String {
    let r = exec(d, cmd).await.unwrap_or_else(|e| panic!("{cmd}: {e:#}"));
    r.rows[0][0].clone()
}

#[tokio::test]
async fn commands_and_replies() {
    let Some(d) = open("12", false).await else { return };
    exec(&d, "FLUSHDB").await.unwrap();
    assert_eq!(value(&d, "PING").await, "PONG");
    assert_eq!(value(&d, "SET greeting \"hello world\"").await, "OK");
    assert_eq!(value(&d, "GET greeting").await, "hello world");
    assert_eq!(value(&d, "GET missing").await, "NULL");
    assert_eq!(value(&d, "INCRBY counter 5").await, "5");
    exec(&d, "HSET h a 1 b 2").await.unwrap();
    let r = exec(&d, "HGETALL h").await.unwrap();
    assert_eq!(r.columns, vec!["field", "value"]);
    assert_eq!(r.rows.len(), 2);
    exec(&d, "ZADD z 1.5 one 2 two").await.unwrap();
    let r = exec(&d, "ZRANGE z 0 -1 WITHSCORES").await.unwrap();
    assert_eq!(r.columns, vec!["member", "score"]);
    assert_eq!(r.rows, vec![vec!["one", "1.5"], vec!["two", "2.0"]]);
    exec(&d, "RPUSH l x y z").await.unwrap();
    let r = exec(&d, "LRANGE l 0 -1").await.unwrap();
    assert_eq!(r.columns, vec!["index", "value"]);
    assert_eq!(r.rows[2], vec!["2", "z"]);
    let r = exec(&d, "CONFIG GET maxmemory").await.unwrap();
    assert_eq!(r.columns, vec!["field", "value"]);
    let r = exec(&d, "INFO server").await.unwrap();
    assert_eq!(r.columns, vec!["section", "field", "value"]);
    assert!(r.rows.iter().any(|row| row[1] == "redis_version"));
    exec(&d, "XADD s 1-1 f v").await.unwrap();
    let r = exec(&d, "XRANGE s - +").await.unwrap();
    assert_eq!(r.rows, vec![vec!["1-1", "{\"f\":\"v\"}"]]);
    // Binary values.
    exec(&d, "SET bin \"\\xff\\x00\"").await.unwrap();
    assert_eq!(value(&d, "GET bin").await, "\\xff00");
    // Server errors carry their code.
    let e = exec(&d, "LPUSH greeting x").await.err().unwrap();
    let db = e.downcast_ref::<sag_core::DbError>().expect("DbError");
    assert_eq!(db.code.as_deref(), Some("WRONGTYPE"));
    // Refused commands.
    assert!(exec(&d, "SUBSCRIBE ch").await.is_err());
    // Transactions on the user connection.
    exec(&d, "MULTI").await.unwrap();
    exec(&d, "SET t1 1").await.unwrap();
    exec(&d, "INCR t1").await.unwrap();
    let r = exec(&d, "EXEC").await.unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(value(&d, "GET t1").await, "2");
}

#[tokio::test]
async fn select_is_separate_from_metadata() {
    let Some(d) = open("14", false).await else { return };
    exec(&d, "FLUSHDB").await.unwrap();
    exec(&d, "SET in14 1").await.unwrap();
    exec(&d, "SELECT 13").await.unwrap();
    exec(&d, "FLUSHDB").await.unwrap();
    exec(&d, "SET in13 1").await.unwrap();
    assert_eq!(d.info().database.as_deref(), Some("db13"));
    // Metadata on db14 does not move the user connection.
    let keys = d
        .list_objects(&ListRequest { schema: Some("db14".into()), kind: Some(ObjectKind::Key), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].name, "in14");
    assert_eq!(keys[0].detail.as_deref(), Some("string"));
    assert_eq!(value(&d, "EXISTS in13").await, "1");
    assert_eq!(value(&d, "EXISTS in14").await, "0");
    let cat = d.catalog().await.unwrap();
    assert!(cat.schemas.iter().any(|s| s.name == "db13"));
    assert!(cat.schemas.iter().any(|s| s.name == "db14"));
    assert_eq!(cat.default_schema.as_deref(), Some("db13"));
    // Filters are MATCH patterns; plain text matches as a substring.
    let keys = d
        .list_objects(&ListRequest {
            schema: Some("db13".into()),
            kind: Some(ObjectKind::Key),
            filter: Some("13".into()),
            limit: Some(10),
        })
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
}

#[tokio::test]
async fn read_only_refuses_writes() {
    let Some(d) = open("15", true).await else { return };
    assert!(exec(&d, "GET anything").await.is_ok());
    let e = exec(&d, "SET a b").await.err().unwrap();
    assert!(format!("{e:#}").contains("read-only"), "{e:#}");
    assert!(exec(&d, "CONFIG SET maxmemory 0").await.is_err());
    assert!(exec(&d, "CONFIG GET maxmemory").await.is_ok());
    assert!(exec(&d, "EVAL \"return 1\" 0").await.is_err());
}

#[tokio::test]
async fn cancel_a_blocking_command() {
    let Some(d) = open("15", false).await else { return };
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "BLPOP nothing-here 0");
    let r2 = run.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        r2.cancel.cancel();
    });
    let t0 = Instant::now();
    let res = d.execute("BLPOP nothing-here 0", &ctx).await;
    assert!(res.is_err());
    assert!(t0.elapsed() < Duration::from_secs(3));
    // The connection is usable again.
    assert_eq!(value(&d, "PING").await, "PONG");
}

async fn browse(
    d: &Arc<dyn Driver>,
    key: &str,
    offset: u64,
    limit: Option<u64>,
    filter: Option<&str>,
) -> (Res, Duration) {
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "browse");
    let req = BrowseRequest {
        table: TableRef::new(Some("db15"), key),
        offset,
        limit,
        filter: filter.map(str::to_string),
        ..Default::default()
    };
    let t0 = Instant::now();
    d.browse(&req, &ctx).await.unwrap();
    let el = t0.elapsed();
    (first_rows(&run).unwrap(), el)
}

#[tokio::test]
async fn browse_keys_of_every_type() {
    let Some(d) = open("15", false).await else { return };
    exec(&d, "SELECT 15").await.unwrap();
    exec(&d, "DEL bs bh bl bset bz bx").await.unwrap();
    exec(&d, "SET bs plain").await.unwrap();
    exec(&d, "HSET bh f1 v1 f2 v2 f3 v3").await.unwrap();
    exec(&d, "RPUSH bl a b c d e").await.unwrap();
    exec(&d, "SADD bset m1 m2").await.unwrap();
    exec(&d, "ZADD bz 3 c 1 a 2 b").await.unwrap();
    for i in 1..=5 {
        exec(&d, &format!("XADD bx {i}-0 n {i}")).await.unwrap();
    }
    let (r, _) = browse(&d, "bs", 0, None, None).await;
    assert_eq!(r.rows, vec![vec!["plain"]]);
    let (r, _) = browse(&d, "bh", 0, None, None).await;
    assert_eq!(r.columns, vec!["field", "value"]);
    assert_eq!(r.rows.len(), 3);
    let (r, _) = browse(&d, "bh", 0, None, Some("f2")).await;
    assert_eq!(r.rows, vec![vec!["f2", "v2"]]);
    let (r, _) = browse(&d, "bl", 1, Some(2), None).await;
    assert_eq!(r.rows, vec![vec!["1", "b"], vec!["2", "c"]]);
    let (r, _) = browse(&d, "bset", 0, None, None).await;
    assert_eq!(r.rows.len(), 2);
    let (r, _) = browse(&d, "bz", 0, None, None).await;
    assert_eq!(r.rows, vec![vec!["a", "1.0"], vec!["b", "2.0"], vec!["c", "3.0"]]);
    let (r, _) = browse(&d, "bx", 2, Some(2), None).await;
    assert_eq!(r.columns, vec!["id", "fields"]);
    assert_eq!(r.rows, vec![vec!["3-0", "{\"n\":\"3\"}"], vec!["4-0", "{\"n\":\"4\"}"]]);
    assert_eq!(d.count(&TableRef::new(Some("db15"), "bl"), None).await.unwrap(), Some(5));
    assert_eq!(d.count(&TableRef::new(Some("db15"), "bx"), None).await.unwrap(), Some(5));
    let det = d.table_details(&TableRef::new(Some("db15"), "bh")).await.unwrap();
    assert_eq!(det.row_estimate, Some(3));
    assert!(det.extra.iter().any(|(k, v)| k == "Type" && v == "hash"));
    assert!(det.extra.iter().any(|(k, _)| k == "Encoding"));
    assert_eq!(det.columns.len(), 2);
}

#[tokio::test]
async fn browse_a_million_elements() {
    let Some(d) = open("15", false).await else { return };
    exec(&d, "SELECT 15").await.unwrap();
    exec(&d, "DEL biglist bighash").await.unwrap();
    let t0 = Instant::now();
    exec(&d, "EVAL \"for i=1,1000000,1000 do local t={} for j=i,i+999 do t[#t+1]='item-'..j end redis.call('RPUSH', KEYS[1], unpack(t)) end return 1\" 1 biglist")
        .await
        .unwrap();
    exec(&d, "EVAL \"for i=1,1000000,500 do local t={} for j=i,i+499 do t[#t+1]='f'..j t[#t+1]='value-'..j end redis.call('HSET', KEYS[1], unpack(t)) end return 1\" 1 bighash")
        .await
        .unwrap();
    eprintln!("populated in {:?}", t0.elapsed());
    let (r, el) = browse(&d, "biglist", 0, None, None).await;
    assert_eq!(r.rows.len(), 1_000_000);
    assert_eq!(r.rows[999_999], vec!["999999", "item-1000000"]);
    eprintln!("list: 1,000,000 elements in {el:?} ({:.0} rows/s)", 1e6 / el.as_secs_f64());
    let (r, el) = browse(&d, "bighash", 0, None, None).await;
    assert_eq!(r.rows.len(), 1_000_000);
    eprintln!("hash: 1,000,000 fields in {el:?} ({:.0} rows/s)", 1e6 / el.as_secs_f64());
    // A page with a limit stops early.
    let (r, el) = browse(&d, "biglist", 500_000, Some(1000), None).await;
    assert_eq!(r.rows.len(), 1000);
    assert_eq!(r.rows[0], vec!["500000", "item-500001"]);
    eprintln!("list page: {el:?}");
    exec(&d, "DEL biglist bighash").await.unwrap();
}
