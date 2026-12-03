//! Tests against a real server. Set `SAG_TEST_CLICKHOUSE_URL=http://user:password@host:8123/database`;
//! every test passes without doing anything when it is unset.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::{
    Cell, ConnectionConfig, DbError, DbKind, Driver, ExecContext, ListRequest, NetTarget, ObjectKind, ObjectRef,
    Outcome, Run, SslMode, TableRef, ValueKind, query_values,
};

fn config() -> Option<(ConnectionConfig, NetTarget)> {
    let url = std::env::var("SAG_TEST_CLICKHOUSE_URL").ok()?;
    let (scheme, rest) = url.split_once("://")?;
    let (auth, rest) = match rest.rsplit_once('@') {
        Some((a, r)) => (Some(a), r),
        None => (None, rest),
    };
    let (hostport, db) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (hostport.to_string(), 8123),
    };
    let mut c = ConnectionConfig::new(DbKind::ClickHouse);
    c.host = host;
    c.port = port;
    c.database = db.to_string();
    if let Some(a) = auth {
        let (u, p) = a.split_once(':').unwrap_or((a, ""));
        c.user = u.to_string();
        c.secrets.password = Some(p.to_string());
    }
    c.tls.mode = if scheme == "https" { SslMode::Require } else { SslMode::Disable };
    let t = NetTarget::direct(&c);
    Some((c, t))
}

async fn driver() -> Option<Arc<dyn Driver>> {
    let (c, t) = config()?;
    Some(sag_clickhouse::connect(&c, &t).await.expect("connect"))
}

async fn run(d: &Arc<dyn Driver>, sql: &str, max_rows: Option<u64>) -> (Arc<Run>, anyhow::Result<()>) {
    let run = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run.clone(), sql);
    ctx.max_rows = max_rows;
    let res = d.execute(sql, &ctx).await;
    (run, res)
}

fn rows(run: &Run) -> Arc<sag_core::ResultSet> {
    run.outcomes()
        .into_iter()
        .find_map(|o| if let Outcome::Rows(r) = o { Some(r) } else { None })
        .expect("a result with rows")
}

#[tokio::test(flavor = "multi_thread")]
async fn connects_and_reports_version() {
    let Some(d) = driver().await else { return };
    let info = d.info();
    assert!(info.version.starts_with("ClickHouse "), "{}", info.version);
    assert!(info.database.is_some());
    let caps = d.capabilities();
    assert!(!caps.edit);
    assert!(caps.object_kinds.contains(&ObjectKind::Dictionary));
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_results() {
    let Some(d) = driver().await else { return };
    let sql = "SELECT toInt8(-5) i8, toUInt64(18446744073709551615) u64, toInt128('-170141183460469231731687303715884105728') i128, \
               toFloat32(1.5) f32, true b, toDecimal64(123.456, 3) dec, 'tab\\there' s, CAST(NULL AS Nullable(String)) n, \
               toDate('2024-02-29') d, toDateTime64('2024-02-29 12:34:56.789', 3, 'UTC') ts, \
               toUUID('61f0c404-5cb3-11e7-907b-a6006ad3dba0') u, [1, 2, 3] arr, map('k', 1) m, \
               toLowCardinality('lc') lc, toFixedString('ab', 2) fs";
    let (r, res) = run(&d, sql, None).await;
    res.unwrap();
    let rs = rows(&r);
    let s = rs.snapshot();
    assert_eq!(s.rows, 1);
    assert_eq!(s.cell(0, 0), Cell::Int(-5));
    assert_eq!(s.cell(0, 1), Cell::UInt(u64::MAX));
    assert_eq!(s.cell(0, 2), Cell::Text("-170141183460469231731687303715884105728"));
    assert_eq!(s.cell(0, 3), Cell::Float(1.5));
    assert_eq!(s.cell(0, 4), Cell::Bool(true));
    assert_eq!(s.cell(0, 5), Cell::Text("123.456"));
    assert_eq!(s.cell(0, 6), Cell::Text("tab\there"));
    assert_eq!(s.cell(0, 7), Cell::Null);
    assert_eq!(s.cell(0, 8), Cell::Text("2024-02-29"));
    assert_eq!(s.cell(0, 9), Cell::Text("2024-02-29 12:34:56.789"));
    assert_eq!(s.cell(0, 10), Cell::Text("61f0c404-5cb3-11e7-907b-a6006ad3dba0"));
    assert_eq!(s.cell(0, 11), Cell::Text("[1,2,3]"));
    assert_eq!(s.cell(0, 12), Cell::Text("{'k':1}"));
    assert_eq!(s.cell(0, 13), Cell::Text("lc"));
    assert_eq!(s.cell(0, 14), Cell::Text("ab"));
    let kinds: Vec<ValueKind> = rs.columns.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        vec![
            ValueKind::Int,
            ValueKind::Int,
            ValueKind::Int,
            ValueKind::Float,
            ValueKind::Bool,
            ValueKind::Decimal,
            ValueKind::Text,
            ValueKind::Text,
            ValueKind::Date,
            ValueKind::Timestamp,
            ValueKind::Uuid,
            ValueKind::Other,
            ValueKind::Other,
            ValueKind::Text,
            ValueKind::Text,
        ]
    );
    assert_eq!(rs.columns[7].nullable, Some(true));
    assert_eq!(rs.columns[13].type_name, "LowCardinality(String)");
}

#[tokio::test(flavor = "multi_thread")]
async fn ddl_insert_and_session_state() {
    let Some(d) = driver().await else { return };
    let db = format!("sag_test_{}", std::process::id());
    let (_, res) = run(&d, &format!("CREATE DATABASE IF NOT EXISTS {db}"), None).await;
    res.unwrap();
    let (r, res) =
        run(&d, &format!("CREATE TABLE {db}.t (id UInt32, name String) ENGINE = MergeTree ORDER BY id"), None).await;
    res.unwrap();
    assert!(matches!(r.outcomes()[0], Outcome::Done { .. }));
    let (r, res) = run(&d, &format!("INSERT INTO {db}.t SELECT number, toString(number) FROM numbers(25)"), None).await;
    res.unwrap();
    match &r.outcomes()[0] {
        Outcome::Done { affected, .. } => assert_eq!(*affected, Some(25)),
        o => panic!("{o:?}"),
    }
    // USE persists in the session and moves the default schema.
    let (_, res) = run(&d, &format!("USE {db}"), None).await;
    res.unwrap();
    assert_eq!(d.info().database.as_deref(), Some(db.as_str()));
    let v = query_values(d.as_ref(), "SELECT count() FROM t").await.unwrap();
    assert_eq!(v[0][0], sag_core::Value::UInt(25));
    // SET persists too.
    let (_, res) = run(&d, "SET max_threads = 3", None).await;
    res.unwrap();
    let v = query_values(d.as_ref(), "SELECT getSetting('max_threads')").await.unwrap();
    assert_eq!(v[0][0].to_plain(), "3");
    // Count via the trait default.
    assert_eq!(d.count(&TableRef::new(Some(&db), "t"), Some("id < 10")).await.unwrap(), Some(10));
    let (_, res) = run(&d, &format!("DROP DATABASE {db}"), None).await;
    res.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn own_format_is_raw_text() {
    let Some(d) = driver().await else { return };
    let (r, res) = run(&d, "SELECT number AS n FROM numbers(3) FORMAT JSONEachRow", None).await;
    res.unwrap();
    let rs = rows(&r);
    assert_eq!(rs.columns[0].name, "JSONEachRow");
    let s = rs.snapshot();
    assert_eq!(s.rows, 3);
    assert_eq!(s.cell(2, 0), Cell::Text(r#"{"n":"2"}"#));
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_carry_code_and_position() {
    let Some(d) = driver().await else { return };
    let (_, res) = run(&d, "SELECT 1 FRM x", None).await;
    let e = res.unwrap_err();
    let db = e.downcast_ref::<DbError>().expect("DbError");
    assert_eq!(db.code.as_deref(), Some("62 (SYNTAX_ERROR)"));
    assert!(db.position.is_some(), "{db:?}");
    let (_, res) = run(&d, "SELECT * FROM no_such_table_here", None).await;
    let e = res.unwrap_err();
    let db = e.downcast_ref::<DbError>().expect("DbError");
    assert!(db.code.as_deref().unwrap().starts_with("60"), "{db:?}");
    // An exception after rows started streaming.
    let (r, res) =
        run(&d, "SELECT number, throwIf(number = 150000) FROM numbers(200000) SETTINGS max_block_size = 1000", None)
            .await;
    let e = res.unwrap_err();
    let db = e.downcast_ref::<DbError>().expect("DbError");
    assert!(db.code.as_deref().unwrap().starts_with("395"), "{db:?}");
    assert!(rows(&r).row_count() > 0);
    // The session still works afterwards.
    let (_, res) = run(&d, "SELECT 1", None).await;
    res.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn row_limit_stops_and_kills() {
    let Some(d) = driver().await else { return };
    let t0 = Instant::now();
    let (r, res) = run(&d, "SELECT number, toString(number) FROM numbers(1000000000)", Some(1000)).await;
    res.unwrap();
    let rs = rows(&r);
    assert_eq!(rs.row_count(), 1000);
    assert!(rs.status().truncated);
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    // A small result that fits exactly is not truncated.
    let (r, res) = run(&d, "SELECT number FROM numbers(10)", Some(10)).await;
    res.unwrap();
    assert!(!rows(&r).status().truncated);
    // The session is free again.
    let (_, res) = run(&d, "SELECT 1", None).await;
    res.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stops_a_running_query() {
    let Some(d) = driver().await else { return };
    let run_ = Arc::new(Run::default());
    let sql = "SELECT count() FROM numbers(100000000000)";
    let ctx = ExecContext::new(run_.clone(), sql);
    let cancel = run_.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel();
    });
    let t0 = Instant::now();
    let res = d.execute(sql, &ctx).await;
    assert!(res.is_err());
    assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
    let (_, res) = run(&d, "SELECT 1", None).await;
    res.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata() {
    let Some(d) = driver().await else { return };
    let db = format!("sag_meta_{}", std::process::id());
    for sql in [
        format!("CREATE DATABASE IF NOT EXISTS {db}"),
        format!(
            "CREATE TABLE {db}.events (id UInt64, ts DateTime, name LowCardinality(String) COMMENT 'who', \
             day Date MATERIALIZED toDate(ts), INDEX idx_name name TYPE bloom_filter GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toYYYYMM(ts) ORDER BY (id, ts) COMMENT 'all events'"
        ),
        format!("CREATE VIEW {db}.v AS SELECT id FROM {db}.events"),
        format!("CREATE MATERIALIZED VIEW {db}.mv ENGINE = MergeTree ORDER BY id AS SELECT id FROM {db}.events"),
        format!("INSERT INTO {db}.events (id, ts, name) VALUES (1, now(), 'a'), (2, now(), 'b')"),
        "CREATE FUNCTION IF NOT EXISTS sag_test_plus AS (a, b) -> a + b".to_string(),
    ] {
        let (_, res) = run(&d, &sql, None).await;
        res.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }
    let cat = d.catalog().await.unwrap();
    let s = cat.schemas.iter().find(|s| s.name == db).expect("schema listed");
    assert_eq!(s.count(ObjectKind::Table), Some(2), "{s:?}"); // events + the MV's inner table
    assert_eq!(s.count(ObjectKind::View), Some(1));
    assert_eq!(s.count(ObjectKind::MaterializedView), Some(1));
    assert!(cat.schemas.iter().find(|s| s.name == "system").unwrap().system);

    let req = ListRequest {
        schema: Some(db.clone()),
        kind: Some(ObjectKind::Table),
        filter: Some("EVE".into()),
        limit: None,
    };
    let tables = d.list_objects(&req).await.unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].name, "events");
    assert_eq!(tables[0].row_estimate, Some(2));
    assert_eq!(tables[0].comment.as_deref(), Some("all events"));
    let funcs = d
        .list_objects(&ListRequest {
            schema: None,
            kind: Some(ObjectKind::Function),
            filter: Some("sag_test".into()),
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(funcs.len(), 1);

    let td = d.table_details(&TableRef::new(Some(&db), "events")).await.unwrap();
    assert_eq!(td.primary_key, vec!["id", "ts"]);
    assert_eq!(td.columns.len(), 4);
    let day = td.column("day").unwrap();
    assert!(day.read_only);
    assert_eq!(day.kind, ValueKind::Date);
    assert_eq!(td.column("name").unwrap().comment.as_deref(), Some("who"));
    assert_eq!(td.column("id").unwrap().pk, Some(1));
    assert!(td.ddl.as_deref().unwrap().contains("CREATE TABLE"));
    assert!(td.indexes.iter().any(|i| i.name == "idx_name"));
    assert!(td.extra.iter().any(|(k, v)| k == "Engine" && v.starts_with("MergeTree")));
    assert_eq!(td.row_estimate, Some(2));

    let view =
        ObjectRef { kind: Some(ObjectKind::View), schema: Some(db.clone()), name: "v".into(), ..Default::default() };
    assert!(d.definition(&view).await.unwrap().unwrap().contains("CREATE VIEW"));
    let f = ObjectRef { kind: Some(ObjectKind::Function), name: "sag_test_plus".into(), ..Default::default() };
    assert!(d.definition(&f).await.unwrap().unwrap().contains("CREATE FUNCTION"));

    for sql in [format!("DROP DATABASE {db}"), "DROP FUNCTION IF EXISTS sag_test_plus".to_string()] {
        let (_, res) = run(&d, &sql, None).await;
        res.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_works_while_a_query_streams() {
    let Some(d) = driver().await else { return };
    let d2 = d.clone();
    let streaming = tokio::spawn(async move {
        run(&d2, "SELECT number, sleepEachRow(0.001) FROM numbers(1500) SETTINGS max_block_size = 10", None).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t0 = Instant::now();
    d.catalog().await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1));
    let (_, res) = streaming.await.unwrap();
    res.unwrap();
}

/// Streams `SAG_TEST_ROWS` (default 5 million) rows and prints the rate. Run with `--release --nocapture`.
#[tokio::test(flavor = "multi_thread")]
async fn throughput() {
    let Some(d) = driver().await else { return };
    let n: u64 = std::env::var("SAG_TEST_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(5_000_000);
    for sql in [
        format!("SELECT number, toString(number) FROM numbers({n})"),
        format!(
            "SELECT number, toString(number) s, number * 1.5 f, toDate(number % 20000) d, number % 2 = 0 b, \
             concat('row ', toString(number), ' of something') t FROM numbers({n})"
        ),
    ] {
        let t0 = Instant::now();
        let (r, res) = run(&d, &sql, None).await;
        res.unwrap();
        let elapsed = t0.elapsed();
        let rs = rows(&r);
        assert_eq!(rs.row_count(), n);
        let snap = rs.snapshot();
        assert_eq!(snap.cell(n - 1, 0), Cell::UInt(n - 1));
        println!(
            "{} columns: {n} rows in {elapsed:?} = {:.0} rows/s, {:.0} MB in memory, first rows after {:?}",
            rs.columns.len(),
            n as f64 / elapsed.as_secs_f64(),
            rs.memory_bytes() as f64 / 1e6,
            rs.status().first_rows,
        );
    }
}
