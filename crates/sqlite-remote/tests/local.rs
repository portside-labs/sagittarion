//! The helper as a local `python3` child process against temporary SQLite files.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::*;
use sag_sqlite_remote::connect_local_process;

/// The interpreter: `SAG_TEST_PYTHON` (e.g. a wrapper running an old Python in a container) or `python3`.
fn py() -> String {
    std::env::var("SAG_TEST_PYTHON").unwrap_or_else(|_| "python3".into())
}

fn have_python() -> bool {
    std::process::Command::new(py())
        .arg("-c")
        .arg("import sqlite3")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn config(path: &Path, create: bool) -> ConnectionConfig {
    let mut c =
        ConnectionConfig { kind: DbKind::Sqlite, path: path.to_string_lossy().into_owned(), ..Default::default() };
    if create {
        c.set_option(opt::CREATE, "true");
    }
    c
}

async fn open_new(dir: &tempfile::TempDir, script: &str) -> Arc<dyn Driver> {
    let d = connect_local_process(&config(&dir.path().join("t.db"), true), &py()).await.unwrap();
    for st in split::split(script, Dialect::Sqlite) {
        let text = st.text(script);
        if !split::is_blank(text, Dialect::Sqlite) {
            run(&d, text).await.unwrap();
        }
    }
    d
}

/// Runs one statement; returns its outcomes.
async fn run(d: &Arc<dyn Driver>, sql: &str) -> anyhow::Result<Vec<Outcome>> {
    run_with(d, sql, |_| {}).await
}

async fn run_with(d: &Arc<dyn Driver>, sql: &str, f: impl FnOnce(&mut ExecContext)) -> anyhow::Result<Vec<Outcome>> {
    let run = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run.clone(), sql);
    f(&mut ctx);
    d.execute(sql, &ctx).await?;
    Ok(run.outcomes())
}

fn rows_of(o: &Outcome) -> (Arc<ResultSet>, Vec<Vec<Value>>) {
    let Outcome::Rows(rs) = o else { panic!("not rows: {o:?}") };
    let snap = rs.snapshot();
    let rows = (0..snap.rows).map(|r| snap.row_values(r)).collect();
    (rs.clone(), rows)
}

async fn query(d: &Arc<dyn Driver>, sql: &str) -> Vec<Vec<Value>> {
    let out = run(d, sql).await.unwrap();
    rows_of(&out[0]).1
}

const SCHEMA: &str = r#"
CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, active BOOLEAN DEFAULT 1, score REAL, avatar BLOB);
CREATE TABLE notes (body TEXT, user_id INTEGER REFERENCES users(id) ON DELETE CASCADE);
CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
CREATE TABLE gen (a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL);
CREATE UNIQUE INDEX users_name ON users(name);
CREATE INDEX notes_expr ON notes(lower(body)) WHERE body IS NOT NULL;
CREATE VIEW active_users AS SELECT id, name FROM users WHERE active;
CREATE TRIGGER notes_ai AFTER INSERT ON notes BEGIN SELECT 1; END;
INSERT INTO users (name, active, score, avatar) VALUES ('ann', 1, 2.0, x'000102'), ('bob', 0, 1.5, NULL), ('cé', 1, 9e999, NULL);
INSERT INTO notes VALUES ('Hello', 1), ('again', 1), (NULL, 2);
INSERT INTO kv VALUES ('a', '1'), ('b', '2');
"#;

#[tokio::test]
async fn metadata() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = open_new(&dir, SCHEMA).await;
    assert!(d.info().version.starts_with("SQLite 3."));
    assert!(d.info().label.starts_with("t.db on "));
    assert!(d.capabilities().edit);

    let cat = d.catalog().await.unwrap();
    assert!(cat.flat);
    assert_eq!(cat.default_schema.as_deref(), Some("main"));
    let main = &cat.schemas[0];
    assert_eq!(main.name, "main");
    assert_eq!(main.count(ObjectKind::Table), Some(4));
    assert_eq!(main.count(ObjectKind::View), Some(1));
    // sqlite_autoindex_* are hidden.
    assert_eq!(main.count(ObjectKind::Index), Some(2));
    assert_eq!(main.count(ObjectKind::Trigger), Some(1));

    let tables = d.list_objects(&ListRequest { kind: Some(ObjectKind::Table), ..Default::default() }).await.unwrap();
    let names: Vec<&str> = tables.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, vec!["gen", "kv", "notes", "users"]);
    assert_eq!(tables[0].schema, None);
    let f = d
        .list_objects(&ListRequest {
            kind: Some(ObjectKind::Table),
            filter: Some("O".into()),
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].name, "notes");
    let idx = d.list_objects(&ListRequest { kind: Some(ObjectKind::Index), ..Default::default() }).await.unwrap();
    assert_eq!(
        idx.iter().map(|o| (o.name.as_str(), o.table.as_deref())).collect::<Vec<_>>(),
        vec![("notes_expr", Some("notes")), ("users_name", Some("users"))]
    );
    let trg = d.list_objects(&ListRequest { kind: Some(ObjectKind::Trigger), ..Default::default() }).await.unwrap();
    assert_eq!(trg[0].table.as_deref(), Some("notes"));

    let u = d.table_details(&TableRef::bare("USERS")).await.unwrap();
    assert_eq!(u.table.name, "users");
    assert_eq!(u.primary_key, vec!["id"]);
    assert_eq!(u.rowid.as_deref(), Some("rowid"));
    assert_eq!(u.columns.len(), 5);
    assert_eq!(u.columns[0].extra.as_deref(), Some("rowid alias, autoincrement"));
    assert_eq!(u.columns[2].kind, ValueKind::Bool);
    assert_eq!(u.columns[2].default.as_deref(), Some("1"));
    assert!(!u.columns[1].nullable);
    let ui = u.indexes.iter().find(|i| i.name == "users_name").unwrap();
    assert!(ui.unique && ui.columns == vec!["name"]);
    assert!(u.ddl.as_deref().unwrap().contains("CREATE UNIQUE INDEX users_name"));

    let n = d.table_details(&TableRef::bare("notes")).await.unwrap();
    assert!(n.primary_key.is_empty());
    assert_eq!(n.key_columns(), vec!["rowid"]);
    assert_eq!(n.foreign_keys.len(), 1);
    let fk = &n.foreign_keys[0];
    assert_eq!(
        (fk.columns.clone(), fk.ref_table.name.as_str(), fk.ref_columns.clone()),
        (vec!["user_id".to_string()], "users", vec!["id".to_string()])
    );
    assert_eq!(fk.on_delete.as_deref(), Some("CASCADE"));
    let ne = &n.indexes[0];
    assert_eq!(ne.columns, vec!["<expression>"]);
    assert_eq!(ne.method.as_deref(), Some("partial"));
    assert_eq!(n.triggers[0].name, "notes_ai");
    assert_eq!(n.triggers[0].timing.as_deref(), Some("AFTER INSERT"));

    let kv = d.table_details(&TableRef::bare("kv")).await.unwrap();
    assert_eq!(kv.rowid, None);
    assert_eq!(kv.key_columns(), vec!["k"]);
    assert!(kv.extra.contains(&("Rowid".into(), "WITHOUT ROWID".into())));
    assert!(kv.indexes.iter().any(|i| i.primary));

    let g = d.table_details(&TableRef::bare("gen")).await.unwrap();
    if g.columns.len() == 2 {
        // table_xinfo (SQLite 3.26+) reports generated columns.
        assert!(g.columns[1].read_only);
        assert_eq!(g.columns[1].extra.as_deref(), Some("generated (virtual)"));
    }

    let v = d.table_details(&TableRef::bare("active_users")).await.unwrap();
    assert!(v.is_view() && v.rowid.is_none() && v.columns.len() == 2);
    let err = d.table_details(&TableRef::bare("nope")).await.unwrap_err();
    assert!(err.to_string().contains("No such table or view"));

    let def = d
        .definition(&ObjectRef { kind: Some(ObjectKind::Index), name: "users_name".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(def.as_deref(), Some("CREATE UNIQUE INDEX users_name ON users(name);"));
    let def = d
        .definition(&ObjectRef { kind: Some(ObjectKind::View), name: "active_users".into(), ..Default::default() })
        .await
        .unwrap();
    assert!(def.unwrap().starts_with("CREATE VIEW active_users"));

    assert_eq!(d.count(&TableRef::bare("users"), None).await.unwrap(), Some(3));
    assert_eq!(d.count(&TableRef::bare("users"), Some("active")).await.unwrap(), Some(2));
    assert!(d.count(&TableRef::bare("users"), Some("nope = 1")).await.is_err());

    // ATTACHed databases show up as schemas (meta queries run on the main connection when it is idle).
    let other = dir.path().join("other.db");
    run(&d, &format!("ATTACH '{}' AS aux", other.display())).await.unwrap();
    run(&d, "CREATE TABLE aux.t2 (x)").await.unwrap();
    let cat = d.catalog().await.unwrap();
    assert!(!cat.flat);
    assert_eq!(cat.schemas.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["main", "aux"]);
    let t2 = d
        .list_objects(&ListRequest { schema: Some("aux".into()), kind: Some(ObjectKind::Table), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(t2[0].schema.as_deref(), Some("aux"));
    let det = d.table_details(&t2[0].table_ref()).await.unwrap();
    assert_eq!(det.table.schema.as_deref(), Some("aux"));
    d.close().await;
}

#[tokio::test]
async fn values_and_statements() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = open_new(&dir, SCHEMA).await;

    let out = run(&d, "SELECT id, name, active, score, avatar, 9223372036854775807 AS big, -9223372036854775808 AS small, NULL AS n FROM users ORDER BY id").await.unwrap();
    let (rs, rows) = rows_of(&out[0]);
    assert_eq!(
        rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["id", "name", "active", "score", "avatar", "big", "small", "n"]
    );
    assert_eq!(rs.columns[0].kind, ValueKind::Int);
    assert_eq!(rs.columns[3].kind, ValueKind::Float);
    assert_eq!(rs.columns[4].kind, ValueKind::Binary);
    assert_eq!(
        rows[0],
        vec![
            Value::Int(1),
            Value::Text("ann".into()),
            Value::Int(1),
            Value::Float(2.0),
            Value::Bytes(vec![0, 1, 2]),
            Value::Int(i64::MAX),
            Value::Int(i64::MIN),
            Value::Null
        ]
    );
    assert_eq!(rows[1][4], Value::Null);
    assert_eq!(rows[2][1], Value::Text("cé".into()));
    assert_eq!(rows[2][3], Value::Float(f64::INFINITY));
    assert!(!rs.status().truncated);

    // Floats survive exactly.
    let rows = query(&d, "SELECT 0.1 + 0.2, 1e-310, -0.0, 123456789.12345679").await;
    assert_eq!(
        rows[0],
        vec![Value::Float(0.1 + 0.2), Value::Float(1e-310), Value::Float(-0.0), Value::Float(123_456_789.123_456_79)]
    );

    // A blob over 1 MiB comes as a 64 KiB preview, with a notice.
    let run_ = Arc::new(Run::default());
    let ctx = ExecContext::new(run_.clone(), "SELECT zeroblob(2000000), length(zeroblob(2000000))");
    d.execute("SELECT zeroblob(2000000), length(zeroblob(2000000))", &ctx).await.unwrap();
    let (_, rows) = rows_of(&run_.outcomes()[0]);
    let Value::Bytes(b) = &rows[0][0] else { panic!() };
    assert_eq!(b.len(), 64 * 1024);
    assert_eq!(rows[0][1], Value::Int(2_000_000));
    assert!(run_.notices()[0].contains("64 KiB"));

    // DML, transactions.
    let out = run(&d, "UPDATE users SET score = score + 1 WHERE active").await.unwrap();
    assert!(matches!(&out[0], Outcome::Done { affected: Some(2), .. }), "{out:?}");
    let out = run(&d, "BEGIN").await.unwrap();
    assert!(matches!(&out[0], Outcome::Done { message: Some(m), affected: None, .. } if m == "BEGIN"));
    assert!(d.in_transaction());
    run(&d, "DELETE FROM notes").await.unwrap();
    // The sidebar sees the open transaction's state (it uses the main connection then).
    assert_eq!(d.count(&TableRef::bare("notes"), None).await.unwrap(), Some(0));
    run(&d, "ROLLBACK").await.unwrap();
    assert!(!d.in_transaction());
    assert_eq!(d.count(&TableRef::bare("notes"), None).await.unwrap(), Some(3));
    let out = run(&d, "CREATE TABLE t3 (x)").await.unwrap();
    assert!(matches!(&out[0], Outcome::Done { affected: None, message: None, .. }));

    // Errors are DbErrors with SQLite's message.
    let e = run(&d, "SELECT * FROM missing").await.unwrap_err();
    assert_eq!(e.downcast_ref::<DbError>().unwrap().message, "no such table: missing");
    let e = run(&d, "SELEC 1").await.unwrap_err();
    assert!(e.to_string().contains("syntax error"));

    // Several statements in one call (the app normally splits them): one outcome each.
    let out = run(&d, "INSERT INTO t3 VALUES (1); INSERT INTO t3 VALUES (2); SELECT count(*) FROM t3; SELECT 'x;y'")
        .await
        .unwrap();
    assert_eq!(out.len(), 4);
    assert_eq!(rows_of(&out[2]).1, vec![vec![Value::Int(2)]]);
    assert_eq!(rows_of(&out[3]).1, vec![vec![Value::Text("x;y".into())]]);

    // Row limits.
    let out = run_with(
        &d,
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000) SELECT x FROM c",
        |c| c.max_rows = Some(10),
    )
    .await
    .unwrap();
    let (rs, rows) = rows_of(&out[0]);
    assert_eq!(rows.len(), 10);
    assert!(rs.status().truncated);
    let out = run_with(&d, "SELECT 1 UNION ALL SELECT 2", |c| c.max_rows = Some(2)).await.unwrap();
    assert!(!rows_of(&out[0]).0.status().truncated);

    // An empty result still has its columns.
    let out = run(&d, "SELECT id, name FROM users WHERE 0").await.unwrap();
    let (rs, rows) = rows_of(&out[0]);
    assert!(rows.is_empty());
    assert_eq!(rs.columns.len(), 2);

    // Read-only statements.
    let e = run_with(&d, "DELETE FROM users", |c| c.read_only = true).await.unwrap_err();
    assert!(
        e.to_string().contains("readonly")
            || e.to_string().contains("read only")
            || e.to_string().contains("query_only"),
        "{e}"
    );
    run(&d, "UPDATE users SET name = name").await.unwrap();
    d.close().await;
}

#[tokio::test]
async fn browse_and_apply() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = open_new(&dir, SCHEMA).await;
    let details = d.table_details(&TableRef::bare("users")).await.unwrap();
    let req = BrowseRequest {
        table: TableRef::bare("users"),
        limit: Some(2),
        order_by: vec![("name".into(), SortDir::Desc)],
        key_columns: details.key_columns(),
        rowid: details.rowid.clone(),
        ..Default::default()
    };
    let run_ = Arc::new(Run::default());
    let ctx = ExecContext::new(run_.clone(), "");
    let info = d.browse(&req, &ctx).await.unwrap();
    assert_eq!(info.key, vec![("id".to_string(), 0)]);
    let (rs, rows) = rows_of(&run_.outcomes()[0]);
    assert_eq!(rows.len(), 2);
    // Primary key present: no hidden rowid column.
    assert_eq!(info.sql, "SELECT * FROM users ORDER BY name DESC LIMIT 2");
    assert_eq!(rs.columns[0].type_name, "INTEGER");
    assert_eq!(rs.columns[2].type_name, "BOOLEAN");
    assert_eq!(rs.columns[2].kind, ValueKind::Bool);
    assert_eq!(rows[0][1], Value::Text("cé".into()));
    assert_eq!(rows[0][2], Value::Bool(true));
    assert_eq!(rs.columns[1].source.as_ref().unwrap().table, TableRef::bare("users"));
    assert_eq!(rs.columns[1].source.as_ref().unwrap().column, "name");

    // A table without a primary key is browsed with its rowid as a hidden column.
    let nd = d.table_details(&TableRef::bare("notes")).await.unwrap();
    let req = BrowseRequest {
        table: TableRef::bare("notes"),
        key_columns: nd.key_columns(),
        rowid: nd.rowid.clone(),
        ..Default::default()
    };
    let run_ = Arc::new(Run::default());
    let info = d.browse(&req, &ExecContext::new(run_.clone(), "")).await.unwrap();
    assert_eq!(info.key, vec![("rowid".to_string(), 0)]);
    let (rs, rows) = rows_of(&run_.outcomes()[0]);
    assert!(rs.columns[0].hidden);
    assert_eq!(rs.columns[0].name, "__sag_rowid");
    assert_eq!(rows[0][0], Value::Int(1));

    // Edits.
    let changes = vec![
        Change::Update {
            table: TableRef::bare("notes"),
            key: vec![("rowid".into(), Value::Int(1))],
            values: vec![("body".into(), Value::Text("Hi".into()))],
        },
        Change::Insert {
            table: TableRef::bare("kv"),
            values: vec![("k".into(), Value::Text("c".into())), ("v".into(), Value::Bytes(vec![1, 2]))],
        },
        Change::Delete { table: TableRef::bare("kv"), key: vec![("k".into(), Value::Text("a".into()))] },
    ];
    assert_eq!(d.apply(&changes).await.unwrap(), 3);
    assert_eq!(query(&d, "SELECT body FROM notes WHERE rowid = 1").await, vec![vec![Value::Text("Hi".into())]]);
    assert_eq!(
        query(&d, "SELECT k, v FROM kv ORDER BY k").await,
        vec![
            vec![Value::Text("b".into()), Value::Text("2".into())],
            vec![Value::Text("c".into()), Value::Bytes(vec![1, 2])]
        ]
    );

    // A change that does not hit exactly one row: nothing is applied.
    let bad = vec![
        Change::Update {
            table: TableRef::bare("notes"),
            key: vec![("rowid".into(), Value::Int(2))],
            values: vec![("body".into(), Value::Text("X".into()))],
        },
        Change::Delete { table: TableRef::bare("kv"), key: vec![("k".into(), Value::Text("zzz".into()))] },
    ];
    let e = d.apply(&bad).await.unwrap_err().to_string();
    assert!(e.contains("Change 2 of 2 would affect 0 rows instead of one; nothing was applied."), "{e}");
    assert_eq!(query(&d, "SELECT body FROM notes WHERE rowid = 2").await, vec![vec![Value::Text("again".into())]]);
    // A constraint error names the change.
    let dup = vec![Change::Insert {
        table: TableRef::bare("users"),
        values: vec![("name".into(), Value::Text("ann".into()))],
    }];
    let e = d.apply(&dup).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("Change 1 of 1 failed; nothing was applied.") && msg.contains("UNIQUE constraint failed"),
        "{msg}"
    );
    // Inside an open transaction edits use a savepoint and leave the transaction open.
    run(&d, "BEGIN").await.unwrap();
    d.apply(&[Change::Delete { table: TableRef::bare("kv"), key: vec![("k".into(), Value::Text("b".into()))] }])
        .await
        .unwrap();
    assert!(d.in_transaction());
    run(&d, "ROLLBACK").await.unwrap();
    assert_eq!(d.count(&TableRef::bare("kv"), None).await.unwrap(), Some(2));
    d.close().await;
}

#[tokio::test]
async fn streaming_cancel_and_concurrency() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = open_new(&dir, SCHEMA).await;

    // A large result streams in batches.
    let n = 300_000;
    let sql = format!(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {n}) SELECT x, 'row ' || x, x * 0.5, NULL FROM c"
    );
    let t0 = Instant::now();
    let out = run(&d, &sql).await.unwrap();
    let (rs, _) = rows_of(&out[0]);
    assert_eq!(rs.row_count(), n);
    let snap = rs.snapshot();
    assert!(snap.batches.len() > 3, "{} batches", snap.batches.len());
    assert_eq!(snap.cell(n - 1, 1).to_value(), Value::Text(format!("row {n}")));
    eprintln!("streamed {n} rows x 4 columns in {:?}", t0.elapsed());

    let other = dir.path().join("other.db");
    run(&d, &format!("ATTACH '{}' AS aux", other.display())).await.unwrap();
    run(&d, "CREATE TABLE aux.t2 (y)").await.unwrap();

    // Cancel a query that never ends; the connection stays usable.
    let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c";
    let run_ = Arc::new(Run::default());
    let ctx = ExecContext::new(run_.clone(), endless);
    let d2 = d.clone();
    let task = tokio::spawn(async move { d2.execute(endless, &ctx).await });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Metadata answers while the main lane is busy (from the second connection, which also sees the
    // attached file).
    let t0 = Instant::now();
    let det =
        tokio::time::timeout(Duration::from_secs(5), d.table_details(&TableRef::bare("users"))).await.unwrap().unwrap();
    assert_eq!(det.columns.len(), 5);
    assert_eq!(d.count(&TableRef::bare("users"), None).await.unwrap(), Some(3));
    let cat = d.catalog().await.unwrap();
    assert_eq!(cat.schemas.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["main", "aux"]);
    let aux = d.table_details(&TableRef::new(Some("aux"), "t2")).await.unwrap();
    assert_eq!(aux.columns[0].name, "y");
    assert!(t0.elapsed() < Duration::from_secs(2));

    let t0 = Instant::now();
    run_.cancel.cancel();
    let r = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    assert!(r.unwrap_err().to_string().contains("Cancelled"));
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(query(&d, "SELECT 42").await, vec![vec![Value::Int(42)]]);

    // Cancel while rows stream: the rows so far are kept.
    let run_ = Arc::new(Run::default());
    let endless_rows = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c";
    let ctx = ExecContext::new(run_.clone(), endless_rows);
    let d2 = d.clone();
    let task = tokio::spawn(async move { d2.execute(endless_rows, &ctx).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    d.cancel();
    run_.cancel.cancel();
    let r = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    assert!(r.is_err());
    let (rs, _) = rows_of(&run_.outcomes()[0]);
    assert!(rs.row_count() > 0);
    assert!(rs.is_finished());
    assert_eq!(query(&d, "SELECT 7").await, vec![vec![Value::Int(7)]]);
    d.close().await;
}

#[tokio::test]
async fn open_modes_and_errors() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    let e = connect_local_process(&config(&missing, false), &py()).await.err().unwrap().to_string();
    assert!(e.contains("No such file on the remote host"), "{e}");
    let e = connect_local_process(&config(dir.path(), false), &py()).await.err().unwrap().to_string();
    assert!(e.contains("is a folder"), "{e}");
    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, vec![7u8; 4096]).unwrap();
    let e = connect_local_process(&config(&junk, false), &py()).await.err().unwrap().to_string();
    assert!(e.contains("is not a valid SQLite database"), "{e}");
    let e = connect_local_process(&config(Path::new(""), false), &py()).await.err().unwrap().to_string();
    assert!(e.contains("Choose a database file"), "{e}");
    let e = connect_local_process(&config(&missing, true), "no-such-python-here").await.err().unwrap().to_string();
    assert!(e.contains("Could not start"), "{e}");

    // Read only: opened with mode=ro and query_only.
    let d = open_new(&dir, "CREATE TABLE t (x); INSERT INTO t VALUES (1);").await;
    d.close().await;
    let mut cfg = config(&dir.path().join("t.db"), false);
    cfg.read_only = true;
    cfg.set_option(opt::FOREIGN_KEYS, "true");
    let d = connect_local_process(&cfg, &py()).await.unwrap();
    assert!(!d.capabilities().edit);
    assert!(d.info().read_only);
    assert!(d.info().details.iter().any(|(k, v)| k == "Foreign keys" && v == "Enforced"));
    assert_eq!(query(&d, "SELECT x FROM t").await, vec![vec![Value::Int(1)]]);
    assert_eq!(query(&d, "PRAGMA foreign_keys").await, vec![vec![Value::Int(1)]]);
    let e = run(&d, "INSERT INTO t VALUES (2)").await.unwrap_err().to_string();
    assert!(e.contains("readonly") || e.contains("read only"), "{e}");
    let e = d
        .apply(&[Change::Delete { table: TableRef::bare("t"), key: vec![("rowid".into(), Value::Int(1))] }])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("read only"));

    // `~` expands on the helper's side.
    let home_rel = dir.path().join("t.db");
    if let Ok(home) = std::env::var("HOME")
        && let Ok(rel) = home_rel.strip_prefix(&home)
    {
        let cfg = config(&Path::new("~").join(rel), false);
        let d2 = connect_local_process(&cfg, &py()).await.unwrap();
        assert!(d2.info().details[0].1.starts_with('/'));
        d2.close().await;
    }
    d.close().await;
    // Closing twice is fine; calls after close fail cleanly.
    d.close().await;
    assert!(run(&d, "SELECT 1").await.is_err());
}
