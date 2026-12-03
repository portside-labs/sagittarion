//! Tests against a running PostgreSQL. Set `SAG_TEST_PG=postgres://user:pass@host:port/db` to run them, e.g.
//!
//! ```sh
//! docker run -d --name sag-test-pg -e POSTGRES_PASSWORD=sagpass -e POSTGRES_USER=sag -e POSTGRES_DB=sagdb -p 55432:5432 postgres:18
//! SAG_TEST_PG=postgres://sag:sagpass@127.0.0.1:55432/sagdb cargo test -p sag-postgres --release -- --nocapture
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::*;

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

async fn driver() -> Option<Arc<dyn Driver>> {
    let c = config()?;
    Some(sag_postgres::connect(&c, &NetTarget::direct(&c)).await.expect("connect"))
}

async fn run(d: &Arc<dyn Driver>, sql: &str, max_rows: Option<u64>) -> Vec<Outcome> {
    let run = Arc::new(Run::new(None));
    let stmts: Vec<String> =
        sag_core::split::split(sql, Dialect::Postgres).iter().map(|s| s.text(sql).to_string()).collect();
    run_statements(d.clone(), stmts, run.clone(), max_rows, false).await;
    run.outcomes()
}

fn rows(o: &Outcome) -> &Arc<ResultSet> {
    match o {
        Outcome::Rows(r) => r,
        other => panic!("expected rows, got {other:?}"),
    }
}

macro_rules! need {
    () => {
        match driver().await {
            Some(d) => d,
            None => {
                eprintln!("SAG_TEST_PG not set; skipping");
                return;
            }
        }
    };
}

#[tokio::test]
async fn types_and_values() {
    let d = need!();
    let info = d.info();
    assert!(info.version.starts_with("PostgreSQL"), "{}", info.version);
    let out = run(
        &d,
        "SELECT 1::int2 AS a, 2::int4 AS b, 9223372036854775807::int8 AS c, 1.5::float8 AS d, true AS e, \
         12345678901234567890.123::numeric AS f, 'hé'::text AS g, '\\xdeadbeef'::bytea AS h, NULL::int AS i, \
         '2024-01-02 03:04:05+00'::timestamptz AS j, '{\"k\": [1,2]}'::jsonb AS k, ARRAY[1,2,3] AS l, \
         'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid AS m, 'NaN'::float8 AS n",
        None,
    )
    .await;
    assert_eq!(out.len(), 1, "{out:?}");
    let rs = rows(&out[0]);
    let s = rs.snapshot();
    assert_eq!(rs.row_count(), 1);
    assert_eq!(s.cell(0, 0), Cell::Int(1));
    assert_eq!(s.cell(0, 1), Cell::Int(2));
    assert_eq!(s.cell(0, 2), Cell::Int(i64::MAX));
    assert_eq!(s.cell(0, 3), Cell::Float(1.5));
    assert_eq!(s.cell(0, 4), Cell::Bool(true));
    assert_eq!(s.cell(0, 5), Cell::Text("12345678901234567890.123"));
    assert_eq!(s.cell(0, 6), Cell::Text("hé"));
    assert_eq!(s.cell(0, 7), Cell::Bytes(&[0xde, 0xad, 0xbe, 0xef]));
    assert_eq!(s.cell(0, 8), Cell::Null);
    assert!(matches!(s.cell(0, 9), Cell::Text(t) if t.starts_with("2024-01-02")));
    assert_eq!(s.cell(0, 10), Cell::Text("{\"k\": [1, 2]}"));
    assert_eq!(s.cell(0, 11), Cell::Text("{1,2,3}"));
    assert!(matches!(s.cell(0, 13), Cell::Float(f) if f.is_nan()));
    assert_eq!(rs.columns[5].kind, ValueKind::Decimal);
    assert_eq!(rs.columns[9].kind, ValueKind::Timestamp);
    assert_eq!(rs.columns[10].kind, ValueKind::Json);
    assert_eq!(rs.columns[12].kind, ValueKind::Uuid);
    assert_eq!(rs.columns[11].type_name, "int4[]");
}

#[tokio::test]
async fn limits_and_truncation() {
    let d = need!();
    let out = run(&d, "SELECT g FROM generate_series(1, 5000) g", Some(1000)).await;
    let rs = rows(&out[0]);
    assert_eq!(rs.row_count(), 1000);
    assert!(rs.status().truncated);

    let out = run(&d, "SELECT g FROM generate_series(1, 1000) g", Some(1000)).await;
    let rs = rows(&out[0]);
    assert_eq!(rs.row_count(), 1000);
    assert!(!rs.status().truncated);

    // The connection is usable after a suspended portal.
    let out = run(&d, "SELECT 42", Some(10)).await;
    assert_eq!(rows(&out[0]).snapshot().cell(0, 0), Cell::Int(42));
}

#[tokio::test]
async fn errors_and_positions() {
    let d = need!();
    let out = run(&d, "SELECT nope FROM pg_class", None).await;
    match &out[0] {
        Outcome::Error { error, position, .. } => {
            assert!(error.contains("nope"), "{error}");
            assert_eq!(*position, Some(8));
        }
        o => panic!("{o:?}"),
    }
    // Still usable.
    let out = run(&d, "SELECT 1", None).await;
    assert!(matches!(out[0], Outcome::Rows(_)));
}

#[tokio::test]
async fn several_commands_in_one_string() {
    let d = need!();
    // Sent as one statement: the server rejects that over the extended protocol, so the driver falls back.
    let run_ = Arc::new(Run::new(None));
    let ctx = ExecContext::new(run_.clone(), "SELECT 1; SELECT 'two'");
    d.execute("SELECT 1; SELECT 'two'", &ctx).await.unwrap();
    let out = run_.outcomes();
    assert_eq!(out.len(), 2, "{out:?}");
    assert_eq!(rows(&out[1]).snapshot().cell(0, 0), Cell::Text("two"));
}

#[tokio::test]
async fn cancel_stops_quickly() {
    let d = need!();
    let r = Arc::new(Run::new(None));
    let rc = r.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        rc.cancel.cancel();
    });
    let t0 = Instant::now();
    run_statements(d.clone(), vec!["SELECT pg_sleep(20)".into()], r.clone(), None, false).await;
    assert!(t0.elapsed() < Duration::from_secs(3), "took {:?}", t0.elapsed());
    assert!(matches!(&r.outcomes()[0], Outcome::Error { .. }));
    // Connection survives.
    let out = run(&d, "SELECT 7", None).await;
    assert_eq!(rows(&out[0]).snapshot().cell(0, 0), Cell::Int(7));
}

#[tokio::test]
async fn schema_browse_and_edit() {
    let d = need!();
    let out = run(
        &d,
        "DROP SCHEMA IF EXISTS sagtest CASCADE;
         CREATE SCHEMA sagtest;
         CREATE TABLE sagtest.people (id serial PRIMARY KEY, name text NOT NULL, age int, note text DEFAULT 'x');
         COMMENT ON TABLE sagtest.people IS 'humans';
         CREATE INDEX people_name ON sagtest.people (name);
         CREATE VIEW sagtest.adults AS SELECT * FROM sagtest.people WHERE age >= 18;
         CREATE FUNCTION sagtest.add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b';
         INSERT INTO sagtest.people (name, age) VALUES ('ann', 30), ('bob', 12), ('cy', 50);",
        None,
    )
    .await;
    assert!(out.iter().all(|o| !matches!(o, Outcome::Error { .. })), "{out:?}");
    if let Outcome::Done { affected, .. } = out.last().unwrap() {
        assert_eq!(*affected, Some(3));
    }

    let cat = d.catalog().await.unwrap();
    let s = cat.schemas.iter().find(|s| s.name == "sagtest").expect("schema listed");
    assert_eq!(s.count(ObjectKind::Table), Some(1));
    assert_eq!(s.count(ObjectKind::View), Some(1));
    assert_eq!(s.count(ObjectKind::Function), Some(1));
    assert_eq!(cat.default_schema.as_deref(), Some("public"));

    let tables = d
        .list_objects(&ListRequest {
            schema: Some("sagtest".into()),
            kind: Some(ObjectKind::Table),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].comment.as_deref(), Some("humans"));
    let funcs = d
        .list_objects(&ListRequest {
            schema: Some("sagtest".into()),
            kind: Some(ObjectKind::Function),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(funcs[0].detail.as_deref(), Some("(a integer, b integer) → integer"));
    let def = d
        .definition(&ObjectRef {
            kind: Some(ObjectKind::Function),
            schema: Some("sagtest".into()),
            name: "add".into(),
            table: None,
            detail: funcs[0].detail.clone(),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(def.contains("SELECT a + b"), "{def}");

    let t = TableRef::new(Some("sagtest"), "people");
    let det = d.table_details(&t).await.unwrap();
    assert_eq!(det.primary_key, vec!["id".to_string()]);
    assert_eq!(det.columns.len(), 4);
    assert!(!det.columns[1].nullable);
    assert_eq!(det.columns[3].default.as_deref(), Some("'x'::text"));
    assert!(det.indexes.iter().any(|i| i.name == "people_name" && i.columns == vec!["name".to_string()]));
    let ddl = det.ddl.clone().unwrap();
    assert!(ddl.contains("CREATE TABLE sagtest.people"), "{ddl}");
    assert!(ddl.contains("CREATE INDEX people_name"), "{ddl}");

    let view = d.table_details(&TableRef::new(Some("sagtest"), "adults")).await.unwrap();
    assert!(view.ddl.unwrap().starts_with("CREATE VIEW"));

    // Browse with sort and filter; result columns know their source table.
    let r = Arc::new(Run::new(None));
    let ctx = ExecContext::new(r.clone(), "");
    let info = d
        .browse(
            &BrowseRequest {
                table: t.clone(),
                offset: 0,
                limit: Some(100),
                order_by: vec![("age".into(), SortDir::Desc)],
                filter: Some("age > 10".into()),
                key_columns: det.key_columns(),
                rowid: None,
            },
            &ctx,
        )
        .await
        .unwrap();
    let rs = rows(&r.outcomes()[0]).clone();
    assert_eq!(rs.row_count(), 3);
    assert_eq!(rs.snapshot().cell(0, 1), Cell::Text("cy"));
    let src = rs.columns[1].source.as_ref().expect("source");
    assert_eq!(src.table.name, "people");
    assert_eq!(src.column, "name");
    assert_eq!(info.key, vec![("id".to_string(), 0)]);

    assert_eq!(d.count(&t, None).await.unwrap(), Some(3));
    assert_eq!(d.count(&t, Some("age < 20")).await.unwrap(), Some(1));

    // Edits: one transaction; a change touching no row rolls everything back.
    let n = d
        .apply(&[
            Change::Update {
                table: t.clone(),
                key: vec![("id".into(), Value::Int(1))],
                values: vec![("age".into(), Value::Int(31))],
            },
            Change::Insert {
                table: t.clone(),
                values: vec![("name".into(), "dee".into()), ("age".into(), Value::Int(4))],
            },
            Change::Delete { table: t.clone(), key: vec![("id".into(), Value::Int(2))] },
        ])
        .await
        .unwrap();
    assert_eq!(n, 3);
    let bad = d
        .apply(&[
            Change::Update {
                table: t.clone(),
                key: vec![("id".into(), Value::Int(1))],
                values: vec![("age".into(), Value::Int(99))],
            },
            Change::Delete { table: t.clone(), key: vec![("id".into(), Value::Int(999))] },
        ])
        .await;
    assert!(bad.is_err());
    let out = run(&d, "SELECT age FROM sagtest.people WHERE id = 1", None).await;
    assert_eq!(rows(&out[0]).snapshot().cell(0, 0), Cell::Int(31));
    assert_eq!(d.count(&t, None).await.unwrap(), Some(3));

    // Transactions are tracked.
    run(&d, "BEGIN", None).await;
    assert!(d.in_transaction());
    run(&d, "ROLLBACK", None).await;
    assert!(!d.in_transaction());

    run(&d, "DROP SCHEMA sagtest CASCADE", None).await;
}

/// Streams millions of rows and reports throughput. Run with `--release -- --nocapture`.
#[tokio::test]
async fn throughput() {
    let d = need!();
    let n: u64 = std::env::var("SAG_BENCH_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(2_000_000);
    let sql = format!(
        "SELECT g AS id, g * 1.5::float8 AS score, 'customer ' || g AS name, (g % 2 = 0) AS even, \
         now() - (g || ' seconds')::interval AS seen, md5(g::text) AS hash FROM generate_series(1, {n}) g"
    );
    // `SAG_BENCH_SQL` measures a query of your own (for example a real table) instead.
    let (sql, n) = match std::env::var("SAG_BENCH_SQL") {
        Ok(q) => {
            let cnt = run(&d, &format!("SELECT count(*) FROM ({q}) x"), None).await;
            let c = match rows(&cnt[0]).snapshot().cell(0, 0) {
                Cell::Int(i) => i as u64,
                _ => 0,
            };
            (q, c)
        }
        Err(_) => (sql, n),
    };
    let t0 = Instant::now();
    let out = run(&d, &sql, None).await;
    let el = t0.elapsed();
    let rs = rows(&out[0]);
    assert_eq!(rs.row_count(), n);
    let st = rs.status();
    eprintln!(
        "postgres: {n} rows x 6 cols in {:.2?} ({:.0} rows/s), first rows after {:?}, {} in memory",
        el,
        n as f64 / el.as_secs_f64(),
        st.first_rows,
        format::bytes(rs.memory_bytes())
    );
    let s = rs.snapshot();
    assert_eq!(s.cell(n - 1, 0), Cell::Int(n as i64));
    let t1 = Instant::now();
    let order = s.sort_order(5, false);
    eprintln!("sort {} rows by text: {:.2?}", order.len(), t1.elapsed());
    let t2 = Instant::now();
    let found = s.find_rows("customer 1999", None);
    eprintln!("find in {} rows: {:.2?} ({} hits)", n, t2.elapsed(), found.len());
}
