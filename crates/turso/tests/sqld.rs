//! Integration tests against a libSQL server (sqld). Set `SAG_TEST_TURSO_URL` (e.g. `http://127.0.0.1:8080`)
//! and, for Turso Cloud, `SAG_TEST_TURSO_TOKEN`; without them the tests pass without doing anything.
//!
//! ```text
//! docker run -d --name sag-test-turso -p 18080:8080 ghcr.io/tursodatabase/libsql-server:latest
//! SAG_TEST_TURSO_URL=http://127.0.0.1:18080 cargo test -p sag-turso
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::{
    BrowseRequest, Cell, Change, ConnectionConfig, DbError, DbKind, Driver, ExecContext, ListRequest, ObjectKind,
    ObjectRef, Outcome, Run, TableRef, Value, ValueKind, query_values,
};

/// The tests share one database, and sqld takes the write lock away from an idle transaction when another
/// connection waits for it, so they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn config() -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_TURSO_URL").ok().filter(|u| !u.is_empty())?;
    let mut c = ConnectionConfig::new(DbKind::Turso);
    c.url = url;
    c.secrets.token = std::env::var("SAG_TEST_TURSO_TOKEN").ok().filter(|t| !t.is_empty());
    Some(c)
}

async fn driver() -> Option<Arc<dyn Driver>> {
    let c = config()?;
    Some(sag_turso::connect(&c).await.expect("connect"))
}

async fn exec(d: &dyn Driver, sql: &str) {
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run, sql);
    d.execute(sql, &ctx).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
}

async fn run(d: &dyn Driver, sql: &str, max_rows: Option<u64>) -> (Arc<Run>, anyhow::Result<()>) {
    let run = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run.clone(), sql);
    ctx.max_rows = max_rows;
    let r = d.execute(sql, &ctx).await;
    (run, r)
}

#[tokio::test]
async fn queries_types_and_streaming() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver().await else { return };
    let d = d.as_ref();
    assert!(d.info().version.starts_with("libSQL"), "{:?}", d.info());
    exec(d, "DROP TABLE IF EXISTS sag_types").await;
    exec(d, "CREATE TABLE sag_types(id INTEGER PRIMARY KEY, name TEXT, score REAL, data BLOB, created DATETIME)").await;
    exec(
        d,
        "INSERT INTO sag_types VALUES (1, 'a''b', 1.5, x'00ff', '2024-01-02 03:04:05'), (2, NULL, NULL, NULL, NULL), \
         (3, 'héllo', -2, x'', '2025-12-31')",
    )
    .await;
    let (r, res) = run(
        d,
        "SELECT id, name, score, data, created, id * 2 AS twice, 9223372036854775807 AS big FROM sag_types ORDER BY id",
        None,
    )
    .await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!("{:?}", r.outcomes()) };
    assert_eq!(rs.columns[0].kind, ValueKind::Int);
    assert_eq!(rs.columns[1].kind, ValueKind::Text);
    assert_eq!(rs.columns[2].kind, ValueKind::Float);
    assert_eq!(rs.columns[3].kind, ValueKind::Binary);
    assert_eq!(rs.columns[4].kind, ValueKind::Timestamp);
    assert_eq!(rs.columns[5].kind, ValueKind::Int);
    let snap = rs.snapshot();
    assert_eq!(snap.rows, 3);
    assert_eq!(snap.cell(0, 1), Cell::Text("a'b"));
    assert_eq!(snap.cell(0, 2), Cell::Float(1.5));
    assert_eq!(snap.cell(0, 3), Cell::Bytes(&[0, 255]));
    assert_eq!(snap.cell(0, 4), Cell::Text("2024-01-02 03:04:05"));
    assert_eq!(snap.cell(1, 1), Cell::Null);
    assert_eq!(snap.cell(2, 1), Cell::Text("héllo"));
    assert_eq!(snap.cell(2, 2), Cell::Float(-2.0));
    assert_eq!(snap.cell(2, 5), Cell::Int(6));
    assert_eq!(snap.cell(0, 6), Cell::Int(i64::MAX));

    // DML counts.
    let (r, res) = run(d, "UPDATE sag_types SET score = 0 WHERE id >= 2", None).await;
    res.unwrap();
    match &r.outcomes()[0] {
        Outcome::Done { affected, .. } => assert_eq!(*affected, Some(2)),
        o => panic!("{o:?}"),
    }

    // A big streamed result, and a limited one.
    let big = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 200000) \
               SELECT x, 'row ' || x AS label, x * 0.5 AS half FROM c";
    let t0 = Instant::now();
    let (r, res) = run(d, big, None).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 200_000);
    assert!(rs.snapshot().batches.len() > 1);
    assert_eq!(rs.snapshot().cell(199_999, 1), Cell::Text("row 200000"));
    eprintln!("200k rows in {:?}", t0.elapsed());
    // A result that fits one pipeline response.
    let t0 = Instant::now();
    let (r, res) = run(d, &big.replace("200000", "50000"), None).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 50_000);
    eprintln!("50k rows in {:?}", t0.elapsed());
    let (r, res) = run(d, big, Some(1000)).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 1000);
    assert!(rs.status().truncated);

    // Errors carry the server's code and the position.
    let (_, res) = run(d, "SELECT 1,\n  frm x", None).await;
    let e = res.unwrap_err();
    let db = e.downcast_ref::<DbError>().expect("DbError");
    assert!(db.position.is_some(), "{db:?}");
    let (_, res) = run(d, "SELECT * FROM sag_missing_table", None).await;
    let e = res.unwrap_err();
    assert!(format!("{e:#}").contains("no such table"), "{e:#}");
    // The session still works after errors.
    let rows = query_values(d, "SELECT count(*) FROM sag_types").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Int(3)]]);
}

#[tokio::test]
async fn transactions_survive_idle_time() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver().await else { return };
    let d = d.as_ref();
    exec(d, "DROP TABLE IF EXISTS sag_tx").await;
    exec(d, "CREATE TABLE sag_tx(a INTEGER)").await;
    assert!(!d.in_transaction());
    exec(d, "BEGIN").await;
    assert!(d.in_transaction());
    exec(d, "INSERT INTO sag_tx VALUES (1)").await;
    // Longer than the server's stream expiry: the keepalive must hold the stream open.
    tokio::time::sleep(Duration::from_secs(13)).await;
    exec(d, "INSERT INTO sag_tx VALUES (2)").await;
    assert!(d.in_transaction());
    let rows = query_values(d, "SELECT count(*) FROM sag_tx").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Int(2)]]);
    exec(d, "ROLLBACK").await;
    assert!(!d.in_transaction());
    let rows = query_values(d, "SELECT count(*) FROM sag_tx").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Int(0)]]);

    exec(d, "BEGIN").await;
    exec(d, "INSERT INTO sag_tx VALUES (3)").await;
    exec(d, "COMMIT").await;
    assert!(!d.in_transaction());
    // Outside a transaction an idle stream is replaced transparently.
    tokio::time::sleep(Duration::from_secs(11)).await;
    let rows = query_values(d, "SELECT count(*) FROM sag_tx").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
}

#[tokio::test]
async fn metadata_browse_and_apply() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver().await else { return };
    let d = d.as_ref();
    for sql in [
        "DROP VIEW IF EXISTS sag_v",
        "DROP TABLE IF EXISTS sag_child",
        "DROP TABLE IF EXISTS sag_parent",
        "DROP TABLE IF EXISTS sag_nopk",
        "CREATE TABLE sag_parent(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL DEFAULT 'x', \
         doubled INTEGER GENERATED ALWAYS AS (id * 2) VIRTUAL)",
        "CREATE UNIQUE INDEX sag_parent_name ON sag_parent(name)",
        "CREATE TABLE sag_child(id INTEGER, parent_id INTEGER REFERENCES sag_parent(id) ON DELETE CASCADE, \
         note TEXT, PRIMARY KEY (id, parent_id))",
        "CREATE TABLE sag_nopk(a TEXT, b INTEGER)",
        "CREATE VIEW sag_v AS SELECT name FROM sag_parent",
        "CREATE TRIGGER sag_trg AFTER INSERT ON sag_parent BEGIN SELECT 1; END",
        "INSERT INTO sag_parent(name) VALUES ('one'), ('two')",
        "INSERT INTO sag_nopk VALUES ('x', 1), ('x', 1), ('y', 2)",
    ] {
        exec(d, sql).await;
    }

    let cat = d.catalog().await.unwrap();
    assert!(cat.flat);
    assert!(cat.schemas[0].count(ObjectKind::Table).unwrap() >= 3);
    assert!(cat.schemas[0].count(ObjectKind::View).unwrap() >= 1);
    assert!(cat.schemas[0].count(ObjectKind::Trigger).unwrap() >= 1);

    let tables = d
        .list_objects(&ListRequest {
            kind: Some(ObjectKind::Table),
            filter: Some("SAG_P".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(tables.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["sag_parent"]);
    let idx = d
        .list_objects(&ListRequest { kind: Some(ObjectKind::Index), filter: Some("sag_".into()), ..Default::default() })
        .await
        .unwrap();
    assert!(idx.iter().any(|o| o.name == "sag_parent_name" && o.table.as_deref() == Some("sag_parent")));

    let p = d.table_details(&TableRef::bare("sag_parent")).await.unwrap();
    assert_eq!(p.primary_key, vec!["id"]);
    assert_eq!(p.rowid, None);
    assert_eq!(p.column("id").unwrap().extra.as_deref(), Some("autoincrement"));
    assert_eq!(p.column("name").unwrap().default.as_deref(), Some("'x'"));
    assert!(!p.column("name").unwrap().nullable);
    assert!(p.column("doubled").unwrap().read_only);
    assert!(p.indexes.iter().any(|i| i.name == "sag_parent_name" && i.unique && i.columns == vec!["name"]));
    assert_eq!(p.triggers.len(), 1);
    assert_eq!(p.triggers[0].timing.as_deref(), Some("AFTER INSERT"));
    assert!(p.ddl.as_deref().unwrap().contains("CREATE UNIQUE INDEX sag_parent_name"));

    let c = d.table_details(&TableRef::new(Some("main"), "sag_child")).await.unwrap();
    assert_eq!(c.primary_key, vec!["id", "parent_id"]);
    assert_eq!(c.foreign_keys.len(), 1);
    assert_eq!(c.foreign_keys[0].columns, vec!["parent_id"]);
    assert_eq!(c.foreign_keys[0].ref_table.name, "sag_parent");
    assert_eq!(c.foreign_keys[0].ref_columns, vec!["id"]);
    assert_eq!(c.foreign_keys[0].on_delete.as_deref(), Some("CASCADE"));

    let n = d.table_details(&TableRef::bare("sag_nopk")).await.unwrap();
    assert_eq!(n.rowid.as_deref(), Some("rowid"));
    assert_eq!(n.key_columns(), vec!["rowid"]);

    let v = d.table_details(&TableRef::bare("sag_v")).await.unwrap();
    assert!(v.is_view());
    let def = d
        .definition(&ObjectRef { kind: Some(ObjectKind::View), name: "sag_v".into(), ..Default::default() })
        .await
        .unwrap()
        .unwrap();
    assert!(def.starts_with("CREATE VIEW sag_v"));

    // Browse with the rowid as a hidden key column.
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "");
    let info = d
        .browse(
            &BrowseRequest {
                table: TableRef::bare("sag_nopk"),
                limit: Some(100),
                key_columns: n.key_columns(),
                rowid: n.rowid.clone(),
                ..Default::default()
            },
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(info.key, vec![("rowid".to_string(), 0)]);
    let Outcome::Rows(rs) = &run.outcomes()[0] else { panic!() };
    assert!(rs.columns[0].hidden);
    assert_eq!(rs.row_count(), 3);
    assert_eq!(d.count(&TableRef::bare("sag_nopk"), Some("a = 'x'")).await.unwrap(), Some(2));

    // apply: all or nothing, one row per change.
    let applied = d
        .apply(&[
            Change::Update {
                table: TableRef::bare("sag_nopk"),
                key: vec![("rowid".into(), Value::Int(3))],
                values: vec![("a".into(), Value::Text("z".into()))],
            },
            Change::Insert {
                table: TableRef::new(Some("main"), "sag_nopk"),
                values: vec![("a".into(), Value::Text("new".into())), ("b".into(), Value::Int(9))],
            },
        ])
        .await
        .unwrap();
    assert_eq!(applied, 2);
    let err = d
        .apply(&[
            Change::Update {
                table: TableRef::bare("sag_nopk"),
                key: vec![("rowid".into(), Value::Int(3))],
                values: vec![("a".into(), Value::Text("should roll back".into()))],
            },
            // Matches two rows: must fail and undo the first change.
            Change::Delete { table: TableRef::bare("sag_nopk"), key: vec![("a".into(), Value::Text("x".into()))] },
        ])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("2 rows"), "{err:#}");
    let rows = query_values(d, "SELECT a FROM sag_nopk WHERE rowid = 3").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Text("z".into())]]);
    let rows = query_values(d, "SELECT count(*) FROM sag_nopk").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Int(4)]]);
}

#[tokio::test]
async fn read_only_and_cancel() {
    let _serial = SERIAL.lock().await;
    let Some(mut c) = config() else { return };
    c.read_only = true;
    let d = sag_turso::connect(&c).await.unwrap();
    let (_, res) = run(d.as_ref(), "CREATE TABLE sag_ro(a)", None).await;
    assert!(format!("{:#}", res.unwrap_err()).contains("read-only"));
    let (_, res) = run(d.as_ref(), "SELECT 1", None).await;
    res.unwrap();

    // Cancel a long query: the driver returns promptly.
    let slow = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 10000000) \
                SELECT sum(x) FROM c";
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), slow);
    let token = run.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
    });
    let t0 = Instant::now();
    let res = d.execute(slow, &ctx).await;
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    assert!(res.is_err());
    // The driver is usable afterwards.
    let rows = query_values(d.as_ref(), "SELECT 41 + 1").await.unwrap();
    assert_eq!(rows, vec![vec![Value::Int(42)]]);
}
