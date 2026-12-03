//! DuckDB driver tests: in-memory and file databases, no server needed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::*;

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("sag-duckdb-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(p.with_extension("db.wal"));
    p
}

async fn open(path: &str, read_only: bool) -> Arc<dyn Driver> {
    let mut c = ConnectionConfig::new(DbKind::DuckDb);
    c.path = path.to_string();
    c.read_only = read_only;
    sag_duckdb::connect(&c).await.expect("connect")
}

/// Runs one statement and returns its outcomes.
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

fn text(v: &Value) -> String {
    v.to_plain()
}

#[tokio::test]
async fn types_render_like_duckdb() {
    let d = open("", false).await;
    let (cols, r) = rows(
        &d,
        "SELECT 1::TINYINT a, 200::UTINYINT b, 170141183460469231731687303715884105727::HUGEINT h,
            42::HUGEINT small_h, 340282366920938463463374607431768211455::UHUGEINT uh, 123.4500::DECIMAL(10,4) d,
            0.1::FLOAT f, 2.5::DOUBLE g, 'x' s, 'ab'::BLOB bl, '101'::BIT bit,
            UUID '6ba7b810-9dad-11d1-80b4-00c04fd430c8' u, DATE '2024-01-02' dt, TIME '01:02:03.5' t,
            TIMETZ '01:02:03.5+05:30' ttz, TIMESTAMP '2024-01-02 03:04:05.12' ts,
            TIMESTAMP_NS '2024-01-02 03:04:05.123456789' tsns, INTERVAL '1 year 2 months 3 days 04:05:06.789' i,
            [1, 2, NULL] l, ['a', 'x,y'] ls, {'a': 1, 'b': 'x'} st, MAP {'k': 1} m, [1, 2]::INT[2] arr,
            '{\"a\":1}'::JSON j, NULL n, true bo, 'infinity'::DATE dinf, DATE '0001-01-01' - 1 bc,
            12345678901234567890123::BIGNUM bn, union_value(num := 2)::UNION(num INT, str VARCHAR) un",
    )
    .await;
    let row = &r[0];
    let get = |name: &str| {
        let i = cols.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no column {name}"));
        (&cols[i], &row[i])
    };
    assert_eq!(get("a").1, &Value::Int(1));
    assert_eq!(get("b").1, &Value::UInt(200));
    assert_eq!(text(get("h").1), "170141183460469231731687303715884105727");
    assert_eq!(get("small_h").1, &Value::Int(42));
    assert_eq!(get("small_h").0.type_name, "HUGEINT");
    assert_eq!(text(get("uh").1), "340282366920938463463374607431768211455");
    assert_eq!(get("d").1, &Value::Text("123.4500".into()));
    assert_eq!(get("d").0.kind, ValueKind::Decimal);
    assert_eq!(get("d").0.type_name, "DECIMAL(10,4)");
    assert_eq!(get("f").1, &Value::Float(0.1));
    assert_eq!(get("g").1, &Value::Float(2.5));
    assert_eq!(get("s").1, &Value::Text("x".into()));
    assert_eq!(get("bl").1, &Value::Bytes(b"ab".to_vec()));
    assert_eq!(text(get("bit").1), "101");
    assert_eq!(get("u").0.kind, ValueKind::Uuid);
    assert_eq!(text(get("u").1), "6ba7b810-9dad-11d1-80b4-00c04fd430c8");
    assert_eq!(text(get("dt").1), "2024-01-02");
    assert_eq!(get("dt").0.kind, ValueKind::Date);
    assert_eq!(text(get("t").1), "01:02:03.5");
    assert_eq!(text(get("ttz").1), "01:02:03.5+05:30");
    assert_eq!(get("ttz").0.type_name, "TIME WITH TIME ZONE");
    assert_eq!(text(get("ts").1), "2024-01-02 03:04:05.12");
    assert_eq!(get("ts").0.kind, ValueKind::Timestamp);
    assert_eq!(text(get("tsns").1), "2024-01-02 03:04:05.123456789");
    assert_eq!(text(get("i").1), "1 year 2 months 3 days 04:05:06.789");
    assert_eq!(text(get("l").1), "[1, 2, NULL]");
    assert_eq!(get("l").0.type_name, "INTEGER[]");
    assert_eq!(get("l").0.kind, ValueKind::Other);
    assert_eq!(text(get("ls").1), "[a, 'x,y']");
    assert_eq!(text(get("st").1), "{'a': 1, 'b': x}");
    assert_eq!(get("st").0.type_name, "STRUCT(a INTEGER, b VARCHAR)");
    assert_eq!(text(get("m").1), "{k=1}");
    assert_eq!(text(get("arr").1), "[1, 2]");
    assert_eq!(get("arr").0.type_name, "INTEGER[2]");
    assert_eq!(get("j").0.kind, ValueKind::Json);
    assert_eq!(text(get("j").1), "{\"a\":1}");
    assert_eq!(get("n").1, &Value::Null);
    assert_eq!(get("bo").1, &Value::Bool(true));
    assert_eq!(text(get("dinf").1), "infinity");
    assert_eq!(text(get("bc").1), "0001-12-31 (BC)");
    assert_eq!(text(get("bn").1), "12345678901234567890123");
    assert_eq!(text(get("un").1), "2");
}

#[tokio::test]
async fn timestamptz_uses_the_session_time_zone() {
    let d = open("", false).await;
    run(&d, "SET TimeZone = 'America/New_York'").await.unwrap();
    let (cols, r) = rows(&d, "SELECT TIMESTAMPTZ '2024-01-02 03:04:05.12+00' tz").await;
    assert_eq!(cols[0].type_name, "TIMESTAMP WITH TIME ZONE");
    assert_eq!(text(&r[0][0]), "2024-01-01 22:04:05.12-05");
    run(&d, "SET TimeZone = 'UTC'").await.unwrap();
    let (_, r) = rows(&d, "SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00' tz").await;
    assert_eq!(text(&r[0][0]), "2024-01-02 03:04:05+00");
}

#[tokio::test]
async fn statements_without_rows_report_counts() {
    let d = open("", false).await;
    let outs = run(&d, "CREATE TABLE t(id INTEGER PRIMARY KEY, name VARCHAR)").await.unwrap();
    assert!(matches!(&outs[..], [Outcome::Done { affected: None, .. }]), "{outs:?}");
    let outs = run(&d, "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, NULL)").await.unwrap();
    assert!(matches!(&outs[..], [Outcome::Done { affected: Some(3), .. }]), "{outs:?}");
    let outs = run(&d, "UPDATE t SET name = 'z' WHERE id >= 2").await.unwrap();
    assert!(matches!(&outs[..], [Outcome::Done { affected: Some(2), .. }]), "{outs:?}");
    let (_, r) = rows(&d, "DELETE FROM t WHERE id = 3 RETURNING id, name").await;
    assert_eq!(r, vec![vec![Value::Int(3), Value::Text("z".into())]]);
    // Several statements in one call each get an outcome.
    let outs = run(&d, "SELECT 1; SELECT 2 AS two; CREATE VIEW v AS SELECT * FROM t").await.unwrap();
    assert_eq!(outs.len(), 3);
    match &outs[1] {
        Outcome::Rows(rs) => assert_eq!(rs.statement, "SELECT 2 AS two"),
        o => panic!("{o:?}"),
    }
    // Transactions are tracked.
    run(&d, "BEGIN TRANSACTION").await.unwrap();
    assert!(d.in_transaction());
    run(&d, "ROLLBACK").await.unwrap();
    assert!(!d.in_transaction());
    // Comment-only input produces nothing.
    assert!(run(&d, "-- nothing").await.unwrap().is_empty());
}

#[tokio::test]
async fn errors_carry_positions() {
    let d = open("", false).await;
    let sql = "SELECT 1,\n  nope FROM range(3)";
    let err = run(&d, sql).await.unwrap_err();
    let db = err.downcast_ref::<DbError>().expect("DbError");
    assert_eq!(db.code.as_deref(), Some("BINDER"));
    assert!(db.message.contains("nope"), "{}", db.message);
    let pos = db.position.expect("position");
    let byte = sql.char_indices().nth(pos - 1).unwrap().0;
    assert!(sql[byte..].starts_with("nope"), "position {pos} points at {:?}", &sql[byte..]);

    let err = run(&d, "SELEC 1").await.unwrap_err();
    let db = err.downcast_ref::<DbError>().expect("DbError");
    assert!(db.message.contains("syntax error"), "{}", db.message);
    assert_eq!(db.position, Some(1));

    let err = run(&d, "SELECT * FROM missing_table").await.unwrap_err();
    assert!(format!("{err:#}").contains("missing_table"));
}

#[tokio::test]
async fn metadata_and_edits() {
    let path = scratch("meta.db");
    let other = scratch("other.db");
    let d = open(path.to_str().unwrap(), false).await;
    let setup = [
        "CREATE TABLE p(id INTEGER PRIMARY KEY, \"Name\" VARCHAR UNIQUE, g INTEGER GENERATED ALWAYS AS (id * 2) VIRTUAL)",
        "CREATE TABLE c(id INTEGER, pid INTEGER REFERENCES p(id), note VARCHAR)",
        "CREATE INDEX c_pid ON c(pid)",
        "CREATE VIEW pv AS SELECT id FROM p",
        "CREATE MACRO add1(a) AS a + 1",
        "CREATE MACRO tm(n) AS TABLE SELECT * FROM range(n)",
        "CREATE SEQUENCE seq1",
        "CREATE SCHEMA s2",
        "CREATE TABLE s2.nokey(x INTEGER, y VARCHAR)",
        "INSERT INTO p (id, \"Name\") VALUES (1, 'one'), (2, 'two')",
        "INSERT INTO s2.nokey VALUES (1, 'a'), (1, 'a'), (2, 'b')",
    ];
    for s in setup {
        run(&d, s).await.unwrap_or_else(|e| panic!("{s}: {e:#}"));
    }
    run(&d, &format!("ATTACH '{}' AS other", other.display())).await.unwrap();
    run(&d, "CREATE TABLE other.main.ot(k INTEGER PRIMARY KEY, v VARCHAR)").await.unwrap();
    run(&d, "INSERT INTO other.main.ot VALUES (1, 'x')").await.unwrap();
    run(&d, "CREATE TEMP TABLE tmp(a INTEGER)").await.unwrap();

    let cat = d.catalog().await.unwrap();
    let names: Vec<&str> = cat.schemas.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(cat.default_schema.as_deref(), Some("main"));
    assert_eq!(names[0], "main", "{names:?}");
    assert!(names.contains(&"s2") && names.contains(&"other.main") && names.contains(&"temp.main"), "{names:?}");
    let main = &cat.schemas[0];
    assert_eq!(main.count(ObjectKind::Table), Some(2));
    assert_eq!(main.count(ObjectKind::View), Some(1));
    assert_eq!(main.count(ObjectKind::Function), Some(2));
    assert_eq!(main.count(ObjectKind::Index), Some(1));
    assert_eq!(main.count(ObjectKind::Sequence), Some(1));
    assert!(cat.schemas.iter().find(|s| s.name == "temp.main").unwrap().system);
    assert!(cat.schemas.iter().find(|s| s.name == "information_schema").unwrap().system);

    let list = |schema: &str, kind| ListRequest { schema: Some(schema.into()), kind: Some(kind), ..Default::default() };
    let tables = d.list_objects(&list("main", ObjectKind::Table)).await.unwrap();
    assert_eq!(tables.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["c", "p"]);
    let fns = d.list_objects(&list("main", ObjectKind::Function)).await.unwrap();
    assert_eq!(
        fns.iter().map(|o| (o.name.as_str(), o.detail.as_deref().unwrap())).collect::<Vec<_>>(),
        [("add1", "(a)"), ("tm", "table (n)")]
    );
    let idx = d.list_objects(&list("main", ObjectKind::Index)).await.unwrap();
    assert_eq!(idx[0].table.as_deref(), Some("c"));
    let other_tables = d.list_objects(&list("other.main", ObjectKind::Table)).await.unwrap();
    assert_eq!(other_tables.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["ot"]);
    let sys_views = d.list_objects(&list("information_schema", ObjectKind::View)).await.unwrap();
    assert!(sys_views.iter().any(|o| o.name == "tables"));

    let p = d.table_details(&TableRef::new(Some("main"), "p")).await.unwrap();
    assert_eq!(p.primary_key, vec!["id"]);
    assert_eq!(p.rowid.as_deref(), Some("rowid"));
    assert_eq!(p.columns.len(), 3);
    assert_eq!(p.columns[0].pk, Some(1));
    assert_eq!(p.columns[1].name, "Name");
    assert!(p.columns[2].read_only, "{:?}", p.columns[2]);
    assert!(p.indexes.iter().any(|i| i.primary && i.columns == ["id"]));
    assert!(p.indexes.iter().any(|i| i.unique && !i.primary && i.columns == ["Name"]));
    assert!(p.ddl.as_deref().unwrap().starts_with("CREATE TABLE p("));
    let c = d.table_details(&TableRef::new(Some("main"), "c")).await.unwrap();
    assert_eq!(c.foreign_keys.len(), 1);
    assert_eq!(c.foreign_keys[0].columns, vec!["pid"]);
    assert_eq!(c.foreign_keys[0].ref_table.name, "p");
    assert_eq!(c.foreign_keys[0].ref_columns, vec!["id"]);
    assert!(c.indexes.iter().any(|i| i.name == "c_pid" && i.columns == ["pid"]));
    let v = d.table_details(&TableRef::new(Some("main"), "pv")).await.unwrap();
    assert!(v.is_view());
    assert_eq!(v.rowid, None);
    let ot = d.table_details(&TableRef::new(Some("other.main"), "ot")).await.unwrap();
    assert_eq!(ot.table.catalog.as_deref(), Some("other"));
    assert_eq!(ot.primary_key, vec!["k"]);

    let def = |kind, name: &str| ObjectRef {
        kind: Some(kind),
        schema: Some("main".into()),
        name: name.into(),
        ..Default::default()
    };
    assert!(d.definition(&def(ObjectKind::View, "pv")).await.unwrap().unwrap().contains("SELECT id FROM p"));
    assert_eq!(
        d.definition(&def(ObjectKind::Function, "add1")).await.unwrap().unwrap(),
        "CREATE MACRO main.add1(a) AS (a + 1);"
    );
    assert!(d.definition(&def(ObjectKind::Function, "tm")).await.unwrap().unwrap().contains("AS TABLE SELECT"));
    assert!(d.definition(&def(ObjectKind::Index, "c_pid")).await.unwrap().unwrap().starts_with("CREATE INDEX"));
    assert!(d.definition(&def(ObjectKind::Sequence, "seq1")).await.unwrap().unwrap().contains("seq1"));

    // Browse with the rowid as the key of a table without a primary key, then edit through it.
    let nokey = TableRef::new(Some("s2"), "nokey");
    let det = d.table_details(&nokey).await.unwrap();
    assert_eq!(det.key_columns(), vec!["rowid"]);
    let req = BrowseRequest {
        table: nokey.clone(),
        limit: Some(100),
        order_by: vec![("y".into(), SortDir::Asc)],
        key_columns: det.key_columns(),
        rowid: det.rowid.clone(),
        ..Default::default()
    };
    let brun = Arc::new(Run::default());
    let info = d.browse(&req, &ExecContext::new(brun.clone(), "")).await.unwrap();
    assert_eq!(info.key, vec![("rowid".to_string(), 0)]);
    let Outcome::Rows(rs) = &brun.outcomes()[0] else { panic!() };
    assert!(rs.columns[0].hidden);
    let snap = rs.snapshot();
    assert_eq!(snap.rows, 3);
    let first_rowid = snap.cell(0, 0).to_value();
    assert_eq!(d.count(&nokey, None).await.unwrap(), Some(3));
    assert_eq!(d.count(&nokey, Some("x = 1")).await.unwrap(), Some(2));

    let n = d
        .apply(&[
            Change::Update {
                table: nokey.clone(),
                key: vec![("rowid".into(), first_rowid.clone())],
                values: vec![("y".into(), Value::Text("A".into()))],
            },
            Change::Insert {
                table: nokey.clone(),
                values: vec![("x".into(), Value::Int(9)), ("y".into(), Value::Null)],
            },
            Change::Delete { table: TableRef::new(Some("main"), "p"), key: vec![("id".into(), Value::Int(2))] },
        ])
        .await
        .unwrap();
    assert_eq!(n, 3);
    assert_eq!(d.count(&nokey, None).await.unwrap(), Some(4));
    assert_eq!(d.count(&TableRef::new(Some("main"), "p"), None).await.unwrap(), Some(1));
    // An update matching two rows is refused and nothing is applied.
    let err = d
        .apply(&[
            Change::Insert { table: nokey.clone(), values: vec![("x".into(), Value::Int(10))] },
            Change::Update {
                table: nokey.clone(),
                key: vec![("x".into(), Value::Int(1))],
                values: vec![("y".into(), Value::Text("q".into()))],
            },
        ])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("affected 2 rows"), "{err:#}");
    assert_eq!(d.count(&nokey, None).await.unwrap(), Some(4));
    // Edits in another attached database go through the catalog name.
    let ot_ref = TableRef::new(Some("other.main"), "ot");
    d.apply(&[Change::Update {
        table: ot_ref.clone(),
        key: vec![("k".into(), Value::Int(1))],
        values: vec![("v".into(), Value::Text("y".into()))],
    }])
    .await
    .unwrap();
    let (_, r) = rows(&d, "SELECT v FROM other.main.ot").await;
    assert_eq!(r[0][0], Value::Text("y".into()));
    assert_eq!(d.count(&ot_ref, None).await.unwrap(), Some(1));

    // Temporary tables live on the query connection.
    run(&d, "INSERT INTO tmp VALUES (1), (2)").await.unwrap();
    let temps = d.list_objects(&list("temp.main", ObjectKind::Table)).await.unwrap();
    assert_eq!(temps.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["tmp"]);
    let tmp = TableRef::new(Some("temp.main"), "tmp");
    let det = d.table_details(&tmp).await.unwrap();
    assert_eq!(det.columns.len(), 1);
    assert_eq!(det.rowid.as_deref(), Some("rowid"));
    assert_eq!(d.count(&tmp, None).await.unwrap(), Some(2));
    let tdef = ObjectRef {
        kind: Some(ObjectKind::Table),
        schema: Some("temp.main".into()),
        name: "tmp".into(),
        ..Default::default()
    };
    assert!(d.definition(&tdef).await.unwrap().unwrap().contains("tmp"));
    d.apply(&[Change::Update {
        table: tmp.clone(),
        key: vec![("rowid".into(), Value::Int(0))],
        values: vec![("a".into(), Value::Int(5))],
    }])
    .await
    .unwrap();
    let (_, r) = rows(&d, "SELECT a FROM tmp ORDER BY rowid").await;
    assert_eq!(r[0][0], Value::Int(5));
    d.close().await;
}

#[tokio::test]
async fn read_only_files_refuse_writes() {
    let path = scratch("ro.db");
    {
        let d = open(path.to_str().unwrap(), false).await;
        run(&d, "CREATE TABLE t AS SELECT * FROM range(10) r(i)").await.unwrap();
        d.close().await;
    }
    // The worker threads close the database asynchronously; give them a moment to release the lock.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let d = open(path.to_str().unwrap(), true).await;
    assert!(d.info().read_only);
    assert!(!d.capabilities().edit);
    let (_, r) = rows(&d, "SELECT count(*) FROM t").await;
    assert_eq!(r[0][0], Value::Int(10));
    assert!(run(&d, "INSERT INTO t VALUES (11)").await.is_err());
    // Read-only per statement on a writable in-memory database.
    let m = open(":memory:", false).await;
    let run2 = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run2, "CREATE TABLE x(i INT)");
    ctx.read_only = true;
    let err = m.execute("CREATE TABLE x(i INT)", &ctx).await.unwrap_err();
    assert!(format!("{err:#}").contains("read-only"));
}

#[tokio::test]
async fn reads_csv_and_parquet() {
    let d = open("", false).await;
    let csv = scratch("data.csv");
    let parquet = scratch("data.parquet");
    std::fs::write(&csv, "id,name,price\n1,apple,1.25\n2,banana,0.5\n3,\"c, d\",10\n").unwrap();
    let (cols, r) = rows(&d, &format!("SELECT * FROM read_csv('{}') ORDER BY id", csv.display())).await;
    assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name", "price"]);
    assert_eq!(r.len(), 3);
    assert_eq!(r[2][1], Value::Text("c, d".into()));
    run(
        &d,
        &format!(
            "COPY (SELECT i, i::VARCHAR AS s FROM range(100000) t(i)) TO '{}' (FORMAT parquet)",
            parquet.display()
        ),
    )
    .await
    .unwrap();
    let t0 = Instant::now();
    let (_, r) = rows(&d, &format!("SELECT * FROM read_parquet('{}')", parquet.display())).await;
    assert_eq!(r.len(), 100_000);
    assert_eq!(r[99_999][1], Value::Text("99999".into()));
    eprintln!("read_parquet: 100k rows in {:?}", t0.elapsed());
}

#[tokio::test]
async fn row_limit_and_cancel() {
    let d = open("", false).await;
    let run1 = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run1.clone(), "q");
    ctx.max_rows = Some(5000);
    d.execute("SELECT * FROM range(100000)", &ctx).await.unwrap();
    let Outcome::Rows(rs) = &run1.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 5000);
    assert!(rs.status().truncated);
    // Exactly at a chunk boundary with nothing after: not truncated.
    let run1 = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run1.clone(), "q");
    ctx.max_rows = Some(2048);
    d.execute("SELECT * FROM range(2048)", &ctx).await.unwrap();
    let Outcome::Rows(rs) = &run1.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 2048);
    assert!(!rs.status().truncated);

    // Cancel a long aggregation before it produces rows.
    let run2 = Arc::new(Run::default());
    let ctx = ExecContext::new(run2.clone(), "q");
    let token = run2.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
    });
    let t0 = Instant::now();
    let res = d.execute("SELECT count(*) FROM range(10000000000) a, range(1000) b", &ctx).await;
    assert!(t0.elapsed() < Duration::from_secs(10), "cancel took {:?}", t0.elapsed());
    // Either an error, or a result set finished as cancelled.
    if res.is_ok() {
        let Outcome::Rows(rs) = &run2.outcomes()[0] else { panic!("{:?}", run2.outcomes()) };
        assert!(rs.status().cancelled);
    }
    // The connection still works afterwards.
    let (_, r) = rows(&d, "SELECT 42").await;
    assert_eq!(r[0][0], Value::Int(42));
}

#[tokio::test]
async fn metadata_is_not_blocked_by_a_streaming_query() {
    let d = open("", false).await;
    run(&d, "CREATE TABLE t AS SELECT 1 AS x").await.unwrap();
    let run1 = Arc::new(Run::default());
    let ctx = ExecContext::new(run1.clone(), "q");
    let d2 = d.clone();
    let long = tokio::spawn(async move { d2.execute("SELECT count(*) FROM range(3000000000) a", &ctx).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t0 = Instant::now();
    let cat = d.catalog().await.unwrap();
    assert!(!cat.schemas.is_empty());
    let _ = d.table_details(&TableRef::new(Some("main"), "t")).await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2), "metadata waited {:?}", t0.elapsed());
    d.cancel();
    run1.cancel.cancel();
    let _ = long.await.unwrap();
}

/// Streams 10M rows of (BIGINT, VARCHAR, DOUBLE) and reports throughput.
#[tokio::test]
async fn streams_ten_million_rows() {
    let d = open("", false).await;
    let sql = "SELECT i, i::VARCHAR AS s, random() AS r FROM range(10000000) t(i)";
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), sql);
    let t0 = Instant::now();
    d.execute(sql, &ctx).await.unwrap();
    let elapsed = t0.elapsed();
    let Outcome::Rows(rs) = &run.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 10_000_000);
    let snap = rs.snapshot();
    assert_eq!(snap.cell(9_999_999, 0), Cell::Int(9_999_999));
    assert_eq!(snap.cell(1234, 1), Cell::Text("1234"));
    assert!(matches!(snap.cell(5, 2), Cell::Float(_)));
    let first = rs.status().first_rows.unwrap();
    eprintln!(
        "10M rows (BIGINT, VARCHAR, DOUBLE): {:.2?}, {:.1} M rows/s, first rows after {:.1?}, {} MB",
        elapsed,
        10.0 / elapsed.as_secs_f64(),
        first,
        rs.memory_bytes() >> 20
    );
}
