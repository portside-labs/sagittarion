//! ODBC driver tests against a real data source. They run only when `SAG_TEST_ODBC_CONN` holds a
//! connection string (or DSN), e.g. for the SQLite ODBC driver:
//!
//! ```text
//! SAG_TEST_ODBC_CONN='Driver=/opt/homebrew/lib/libsqlite3odbc.dylib;Database=/tmp/sag-odbc.db'
//! ```
//!
//! or PostgreSQL through psqlodbc (`Driver=/opt/homebrew/lib/psqlodbcw.so;Server=…;Port=…;Database=…`,
//! with `SAG_TEST_ODBC_USER` / `SAG_TEST_ODBC_PASSWORD`). Without it every test passes without doing
//! anything. `SAG_TEST_ODBC_ROWS` sets the size of the throughput test (default 1,000,000).

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::*;

/// The tests share tables; run them one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn conn_string() -> Option<String> {
    std::env::var("SAG_TEST_ODBC_CONN").ok().filter(|s| !s.trim().is_empty())
}

async fn open(read_only: bool) -> Option<Arc<dyn Driver>> {
    let url = conn_string()?;
    let mut c = ConnectionConfig::new(DbKind::Odbc);
    c.url = url;
    c.user = std::env::var("SAG_TEST_ODBC_USER").unwrap_or_default();
    c.secrets.password = std::env::var("SAG_TEST_ODBC_PASSWORD").ok();
    c.read_only = read_only;
    Some(sag_odbc::connect(&c).await.unwrap_or_else(|e| panic!("connect: {e:#}")))
}

async fn run(d: &Arc<dyn Driver>, sql: &str) -> anyhow::Result<Vec<Outcome>> {
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), sql);
    d.execute(sql, &ctx).await?;
    Ok(run.outcomes())
}

async fn rows(d: &Arc<dyn Driver>, sql: &str) -> (Vec<ColumnMeta>, Vec<Vec<Value>>) {
    let outs = run(d, sql).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    for o in outs {
        if let Outcome::Rows(rs) = o {
            let snap = rs.snapshot();
            let mut out = Vec::new();
            snap.for_each_row(|_, b, r| out.push((0..b.columns.len()).map(|c| b.cell(r, c).to_value()).collect()));
            return (rs.columns.clone(), out);
        }
    }
    panic!("{sql}: no rows");
}

fn num(v: &Value) -> f64 {
    match v {
        Value::Int(i) => *i as f64,
        Value::UInt(u) => *u as f64,
        Value::Float(f) => *f,
        Value::Text(s) => s.trim().parse().unwrap_or_else(|_| panic!("not a number: {s:?}")),
        v => panic!("not a number: {v:?}"),
    }
}

fn is_sqlite(d: &Arc<dyn Driver>) -> bool {
    d.info().version.to_ascii_lowercase().contains("sqlite")
}

async fn default_schema(d: &Arc<dyn Driver>) -> Option<String> {
    let cat = d.catalog().await.unwrap();
    if cat.flat { Some(String::new()) } else { cat.default_schema.clone() }
}

#[tokio::test]
async fn reads_types_metadata_and_saves_edits() {
    let _serial = SERIAL.lock().await;
    let Some(d) = open(false).await else { return };
    let info = d.info();
    assert!(!info.version.is_empty());
    eprintln!("connected: {} ({})", info.version, info.label);

    let _ = run(&d, "DROP TABLE sag_odbc_t").await;
    run(
        &d,
        "CREATE TABLE sag_odbc_t (id INTEGER PRIMARY KEY, name VARCHAR(20), amount DECIMAL(10,2), \
         score DOUBLE PRECISION, note TEXT, flag SMALLINT)",
    )
    .await
    .unwrap();
    let long = "x".repeat(10_000);
    let outs = run(
        &d,
        &format!(
            "INSERT INTO sag_odbc_t VALUES (1, 'one', 12.50, 0.25, 'short', 1), \
             (2, 'ñandú 名前 😀', -0.5, NULL, '{long}', 0), (3, NULL, NULL, 1e10, NULL, NULL)"
        ),
    )
    .await
    .unwrap();
    assert!(matches!(outs[0], Outcome::Done { affected: Some(3), .. }), "{outs:?}");

    let (cols, r) = rows(&d, "SELECT id, name, amount, score, note, flag FROM sag_odbc_t ORDER BY id").await;
    assert_eq!(
        cols.iter().map(|c| c.name.to_lowercase()).collect::<Vec<_>>(),
        ["id", "name", "amount", "score", "note", "flag"]
    );
    assert_eq!(cols[0].kind, ValueKind::Int);
    assert_eq!(cols[3].kind, ValueKind::Float);
    assert_eq!(r.len(), 3);
    assert_eq!(r[0][0], Value::Int(1));
    assert_eq!(r[0][1], Value::Text("one".into()));
    assert_eq!(num(&r[0][2]), 12.5);
    assert_eq!(r[0][3], Value::Float(0.25));
    assert_eq!(r[0][4], Value::Text("short".into()));
    assert_eq!(num(&r[0][5]), 1.0);
    assert_eq!(r[1][1], Value::Text("ñandú 名前 😀".into()), "wide text round trip");
    assert_eq!(num(&r[1][2]), -0.5);
    assert_eq!(r[1][3], Value::Null);
    assert_eq!(r[1][4], Value::Text(long.clone()), "long text");
    assert_eq!(r[2][1], Value::Null);
    assert_eq!(r[2][3], Value::Float(1e10));

    // Updates report their row counts.
    let outs = run(&d, "UPDATE sag_odbc_t SET flag = 5 WHERE id >= 2").await.unwrap();
    assert!(matches!(outs[0], Outcome::Done { affected: Some(2), .. }), "{outs:?}");
    run(&d, "UPDATE sag_odbc_t SET flag = 0 WHERE id >= 2").await.unwrap();

    // Errors carry the SQLSTATE.
    let err = run(&d, "SELECT * FROM sag_odbc_missing").await.unwrap_err();
    let db = err.downcast_ref::<DbError>().expect("DbError");
    assert_eq!(db.code.as_deref().map(str::len), Some(5), "{db:?}");
    assert!(!db.message.is_empty());

    // Metadata.
    let schema = default_schema(&d).await;
    let cat = d.catalog().await.unwrap();
    eprintln!(
        "catalog: flat={} default={:?} schemas={:?}",
        cat.flat,
        cat.default_schema,
        cat.schemas.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    let tables = d
        .list_objects(&ListRequest { schema: schema.clone(), kind: Some(ObjectKind::Table), ..Default::default() })
        .await
        .unwrap();
    let t = tables.iter().find(|o| o.name.eq_ignore_ascii_case("sag_odbc_t")).expect("table listed");
    let tref = t.table_ref();
    let det = d.table_details(&tref).await.unwrap();
    assert_eq!(det.columns.len(), 6);
    assert_eq!(det.primary_key.iter().map(|k| k.to_lowercase()).collect::<Vec<_>>(), ["id"]);
    assert_eq!(det.columns[0].pk, Some(1));
    assert!(det.columns[1].data_type.to_lowercase().contains("char"), "{:?}", det.columns[1]);
    assert_eq!(det.columns[2].kind, ValueKind::Decimal);
    let filtered = d
        .list_objects(&ListRequest {
            schema: schema.clone(),
            kind: Some(ObjectKind::Table),
            filter: Some("ODBC_T".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(filtered.iter().any(|o| o.name.eq_ignore_ascii_case("sag_odbc_t")));

    // Browse a page (offset skipped while reading), count.
    let pk = det.primary_key[0].clone();
    let req = BrowseRequest {
        table: tref.clone(),
        offset: 1,
        limit: Some(1),
        order_by: vec![(pk.clone(), SortDir::Asc)],
        key_columns: det.key_columns(),
        ..Default::default()
    };
    let brun = Arc::new(Run::default());
    let bi = d.browse(&req, &ExecContext::new(brun.clone(), "")).await.unwrap();
    assert_eq!(bi.key, vec![(pk.clone(), 0)]);
    let Outcome::Rows(rs) = &brun.outcomes()[0] else { panic!() };
    let snap = rs.snapshot();
    assert_eq!(snap.rows, 1);
    assert_eq!(snap.cell(0, 0).to_value(), Value::Int(2));
    assert!(rs.status().truncated);
    assert_eq!(d.count(&tref, None).await.unwrap(), Some(3));
    assert_eq!(d.count(&tref, Some("id > 1")).await.unwrap(), Some(2));

    // Edits, in one transaction.
    let col = |n: &str| det.columns.iter().find(|c| c.name.eq_ignore_ascii_case(n)).unwrap().name.clone();
    let n = d
        .apply(&[
            Change::Update {
                table: tref.clone(),
                key: vec![(pk.clone(), Value::Int(1))],
                values: vec![(col("name"), Value::Text("uno ✓".into())), (col("score"), Value::Float(1.5))],
            },
            Change::Insert {
                table: tref.clone(),
                values: vec![(pk.clone(), Value::Int(4)), (col("flag"), Value::Int(0)), (col("note"), Value::Null)],
            },
            Change::Delete { table: tref.clone(), key: vec![(pk.clone(), Value::Int(3))] },
        ])
        .await
        .unwrap_or_else(|e| panic!("apply: {e:#}"));
    assert_eq!(n, 3);
    let (_, r) = rows(&d, "SELECT name, score FROM sag_odbc_t WHERE id = 1").await;
    assert_eq!(r[0][0], Value::Text("uno ✓".into()));
    assert_eq!(r[0][1], Value::Float(1.5));
    assert_eq!(d.count(&tref, None).await.unwrap(), Some(3));
    // An update matching two rows is refused and nothing is saved.
    let err = d
        .apply(&[
            Change::Insert { table: tref.clone(), values: vec![(pk.clone(), Value::Int(5))] },
            Change::Update {
                table: tref.clone(),
                key: vec![(col("flag"), Value::Int(0))],
                values: vec![(col("name"), Value::Text("q".into()))],
            },
        ])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("affected 2 rows"), "{err:#}");
    assert_eq!(d.count(&tref, None).await.unwrap(), Some(3));

    if is_sqlite(&d) {
        // SQLite does not enforce VARCHAR lengths: a value longer than the declared size is still read whole.
        let wide = "y".repeat(300);
        run(&d, &format!("UPDATE sag_odbc_t SET name = '{wide}' WHERE id = 2")).await.unwrap();
        let (_, r) = rows(&d, "SELECT name FROM sag_odbc_t WHERE id = 2").await;
        assert_eq!(r[0][0], Value::Text(wide));
        let def = d
            .definition(&ObjectRef {
                kind: Some(ObjectKind::Table),
                schema: schema.clone(),
                name: "sag_odbc_t".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(def.unwrap_or_default().contains("CREATE TABLE"));
    }
    run(&d, "DROP TABLE sag_odbc_t").await.unwrap();
    d.close().await;
}

#[tokio::test]
async fn read_only_connections_refuse_writes() {
    let _serial = SERIAL.lock().await;
    let Some(d) = open(true).await else { return };
    let err = run(&d, "CREATE TABLE sag_odbc_ro (x INTEGER)").await.unwrap_err();
    assert!(format!("{err:#}").contains("read-only"), "{err:#}");
    let (_, r) = rows(&d, "SELECT 1").await;
    assert_eq!(num(&r[0][0]), 1.0);
    assert!(d.apply(&[]).await.is_err());
}

#[tokio::test]
async fn cancels_a_running_query() {
    let _serial = SERIAL.lock().await;
    let Some(d) = open(false).await else { return };
    let slow = std::env::var("SAG_TEST_ODBC_SLOW").unwrap_or_else(|_| {
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c".to_string()
    });
    let run1 = Arc::new(Run::default());
    let ctx = ExecContext::new(run1.clone(), slow.clone());
    let token = run1.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        token.cancel();
    });
    let t0 = Instant::now();
    let res = d.execute(&slow, &ctx).await;
    eprintln!("cancel returned after {:?}: {:?}", t0.elapsed(), res.as_ref().err().map(|e| format!("{e:#}")));
    assert!(t0.elapsed() < Duration::from_secs(10), "cancel took {:?}", t0.elapsed());
    if res.is_ok() {
        let Outcome::Rows(rs) = &run1.outcomes()[0] else { panic!("{:?}", run1.outcomes()) };
        assert!(rs.status().cancelled);
    }
    // The connection still works.
    let (_, r) = rows(&d, "SELECT 42").await;
    assert_eq!(num(&r[0][0]), 42.0);
}

#[tokio::test]
async fn streams_many_rows() {
    let _serial = SERIAL.lock().await;
    let Some(d) = open(false).await else { return };
    let n: u64 = std::env::var("SAG_TEST_ODBC_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
    let _ = run(&d, "DROP TABLE sag_odbc_big").await;
    run(&d, "CREATE TABLE sag_odbc_big (id INTEGER, s VARCHAR(40), f DOUBLE PRECISION)").await.unwrap();
    let t0 = Instant::now();
    run(
        &d,
        &format!(
            "INSERT INTO sag_odbc_big (id, s, f) WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c \
             WHERE x < {n}) SELECT x, 'row ' || x, x / 3.0 FROM c"
        ),
    )
    .await
    .unwrap();
    eprintln!("inserted {n} rows in {:.2?}", t0.elapsed());

    let sql = "SELECT id, s, f FROM sag_odbc_big";
    let run1 = Arc::new(Run::default());
    let ctx = ExecContext::new(run1.clone(), sql);
    let t0 = Instant::now();
    d.execute(sql, &ctx).await.unwrap();
    let elapsed = t0.elapsed();
    let Outcome::Rows(rs) = &run1.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), n);
    let snap = rs.snapshot();
    assert_eq!(snap.cell(0, 1).to_value(), Value::Text("row 1".into()));
    eprintln!(
        "ODBC {n} rows (INTEGER, VARCHAR(40), DOUBLE): {:.2?}, {:.2} M rows/s, first rows after {:.1?}",
        elapsed,
        n as f64 / 1e6 / elapsed.as_secs_f64(),
        rs.status().first_rows.unwrap_or_default()
    );

    // A row limit stops early and says rows were left.
    let run2 = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run2.clone(), sql);
    ctx.max_rows = Some(1000);
    d.execute(sql, &ctx).await.unwrap();
    let Outcome::Rows(rs) = &run2.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 1000);
    assert!(rs.status().truncated);
    run(&d, "DROP TABLE sag_odbc_big").await.unwrap();
}

/// The driver manager's lists. `SAG_TEST_ODBC_DSN` names a data source that must be listed (point
/// `ODBCSYSINI`/`ODBCINI` at a scratch directory to test without touching the system's files).
#[test]
fn lists_drivers_and_data_sources() {
    if conn_string().is_none() {
        return;
    }
    let drivers = sag_odbc::drivers().unwrap_or_else(|e| panic!("drivers: {e:#}"));
    let sources = sag_odbc::data_sources().unwrap_or_else(|e| panic!("data sources: {e:#}"));
    eprintln!("ODBC drivers: {drivers:?}; data sources: {sources:?}");
    if let Ok(dsn) = std::env::var("SAG_TEST_ODBC_DSN") {
        assert!(sources.iter().any(|(n, _)| *n == dsn), "{dsn} not in {sources:?}");
    }
}
