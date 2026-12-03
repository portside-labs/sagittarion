use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::*;

fn tmp_path(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("sag-sqlite-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    dir.to_string_lossy().into_owned()
}

async fn open(path: &str) -> Arc<dyn Driver> {
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.path = path.into();
    c.set_option(opt::CREATE, "true");
    sag_sqlite::open(&c).await.expect("open")
}

async fn run(d: &Arc<dyn Driver>, sql: &str, max_rows: Option<u64>) -> Vec<Outcome> {
    let run = Arc::new(Run::new(None));
    let stmts: Vec<String> = split::split(sql, Dialect::Sqlite).iter().map(|s| s.text(sql).to_string()).collect();
    run_statements(d.clone(), stmts, run.clone(), max_rows, false).await;
    run.outcomes()
}

fn rows(o: &Outcome) -> &Arc<ResultSet> {
    match o {
        Outcome::Rows(r) => r,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[tokio::test]
async fn missing_file_is_an_error_unless_creating() {
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.path = tmp_path("missing.db");
    let err = sag_sqlite::open(&c).await.err().expect("should fail");
    assert!(err.to_string().contains("No such file"), "{err}");
    let notdb = tmp_path("notdb.txt");
    std::fs::write(&notdb, "hello, this is not a database at all, really not at all......................").unwrap();
    c.path = notdb;
    let err = sag_sqlite::open(&c).await.err().expect("should fail");
    assert!(err.to_string().contains("not a valid SQLite database"), "{err}");
}

#[tokio::test]
async fn values_types_and_errors() {
    let d = open(":memory:").await;
    assert!(d.info().version.starts_with("SQLite 3."));
    let out = run(
        &d,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL, ok BOOLEAN, data BLOB, at DATETIME);
         INSERT INTO t VALUES (1, 'ann', 1.5, 1, x'DEADBEEF', '2024-01-02 03:04:05'), (2, 'bob', NULL, 0, NULL, NULL);
         SELECT id, name, score, ok, data, at, id * 2 AS twice, 'x' || name AS lit FROM t ORDER BY id;",
        None,
    )
    .await;
    assert_eq!(out.len(), 3, "{out:?}");
    match &out[1] {
        Outcome::Done { affected, .. } => assert_eq!(*affected, Some(2)),
        o => panic!("{o:?}"),
    }
    let rs = rows(&out[2]);
    let s = rs.snapshot();
    assert_eq!(rs.row_count(), 2);
    assert_eq!(s.cell(0, 0), Cell::Int(1));
    assert_eq!(s.cell(0, 1), Cell::Text("ann"));
    assert_eq!(s.cell(0, 2), Cell::Float(1.5));
    assert_eq!(s.cell(0, 3), Cell::Bool(true));
    assert_eq!(s.cell(1, 3), Cell::Bool(false));
    assert_eq!(s.cell(0, 4), Cell::Bytes(&[0xde, 0xad, 0xbe, 0xef]));
    assert_eq!(s.cell(1, 2), Cell::Null);
    assert_eq!(s.cell(0, 6), Cell::Int(2));
    assert_eq!(rs.columns[5].kind, ValueKind::Timestamp);
    assert_eq!(rs.columns[6].kind, ValueKind::Int);
    let src = rs.columns[1].source.as_ref().unwrap();
    assert_eq!((src.table.name.as_str(), src.column.as_str()), ("t", "name"));
    assert!(rs.columns[6].source.is_none());

    // Empty results keep their columns.
    let out = run(&d, "SELECT * FROM t WHERE id > 100", None).await;
    assert_eq!(rows(&out[0]).columns.len(), 6);

    let out = run(&d, "SELECT nope FROM t", None).await;
    match &out[0] {
        Outcome::Error { error, position, .. } => {
            assert!(error.contains("no such column: nope"), "{error}");
            assert_eq!(*position, Some(8));
        }
        o => panic!("{o:?}"),
    }
}

#[tokio::test]
async fn limits() {
    let d = open(":memory:").await;
    let q = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5000) SELECT x FROM c";
    let out = run(&d, q, Some(1000)).await;
    assert_eq!(rows(&out[0]).row_count(), 1000);
    assert!(rows(&out[0]).status().truncated);
    let q = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000) SELECT x FROM c";
    let out = run(&d, q, Some(1000)).await;
    assert_eq!(rows(&out[0]).row_count(), 1000);
    assert!(!rows(&out[0]).status().truncated);
}

#[tokio::test]
async fn schema_browse_edit() {
    let path = tmp_path("schema.db");
    let d = open(&path).await;
    let out = run(
        &d,
        "CREATE TABLE author (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE);
         CREATE TABLE book (title TEXT, author_id INTEGER REFERENCES author(id) ON DELETE CASCADE, year INT DEFAULT 2000);
         CREATE INDEX book_year ON book(year);
         CREATE VIEW recent AS SELECT * FROM book WHERE year > 2010;
         CREATE TRIGGER book_ins AFTER INSERT ON book BEGIN SELECT 1; END;
         INSERT INTO author(name) VALUES ('le guin'), ('banks');
         INSERT INTO book VALUES ('dispossessed', 1, 1974), ('excession', 2, 1996), ('surface detail', 2, 2010), ('hydrogen sonata', 2, 2012);",
        None,
    )
    .await;
    assert!(out.iter().all(|o| !matches!(o, Outcome::Error { .. })), "{out:?}");
    let cat = d.catalog().await.unwrap();
    assert!(cat.flat);
    let main = &cat.schemas[0];
    assert_eq!(main.count(ObjectKind::Table), Some(2));
    assert_eq!(main.count(ObjectKind::View), Some(1));
    assert_eq!(main.count(ObjectKind::Index), Some(1));
    assert_eq!(main.count(ObjectKind::Trigger), Some(1));

    let tables = d.list_objects(&ListRequest { kind: Some(ObjectKind::Table), ..Default::default() }).await.unwrap();
    assert_eq!(tables.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["author", "book"]);

    let book = d.table_details(&TableRef::bare("book")).await.unwrap();
    assert!(book.primary_key.is_empty());
    assert_eq!(book.rowid.as_deref(), Some("rowid"));
    assert_eq!(book.key_columns(), vec!["rowid".to_string()]);
    assert_eq!(book.foreign_keys.len(), 1);
    assert_eq!(book.foreign_keys[0].ref_table.name, "author");
    assert_eq!(book.foreign_keys[0].on_delete.as_deref(), Some("CASCADE"));
    assert_eq!(book.indexes[0].name, "book_year");
    assert_eq!(book.triggers[0].timing.as_deref(), Some("AFTER INSERT"));
    assert_eq!(book.columns[2].default.as_deref(), Some("2000"));
    let ddl = book.ddl.unwrap();
    assert!(ddl.contains("CREATE INDEX book_year") && ddl.contains("CREATE TRIGGER book_ins"), "{ddl}");

    let author = d.table_details(&TableRef::bare("author")).await.unwrap();
    assert_eq!(author.primary_key, vec!["id".to_string()]);
    assert!(author.indexes.iter().any(|i| i.unique && i.columns == vec!["name".to_string()]));

    // Browse a rowid table: the rowid is a hidden first column.
    let r = Arc::new(Run::new(None));
    let info = d
        .browse(
            &BrowseRequest {
                table: TableRef::bare("book"),
                offset: 1,
                limit: Some(2),
                order_by: vec![("year".into(), SortDir::Asc)],
                filter: Some("year > 1900".into()),
                key_columns: vec!["rowid".into()],
                rowid: Some("rowid".into()),
            },
            &ExecContext::new(r.clone(), ""),
        )
        .await
        .unwrap();
    let rs = rows(&r.outcomes()[0]).clone();
    assert_eq!(rs.row_count(), 2);
    assert!(rs.columns[0].hidden);
    assert_eq!(info.key, vec![("rowid".to_string(), 0)]);
    let s = rs.snapshot();
    assert_eq!(s.cell(0, 1), Cell::Text("excession"));
    let excession_rowid = match s.cell(0, 0) {
        Cell::Int(i) => i,
        c => panic!("{c:?}"),
    };

    assert_eq!(d.count(&TableRef::bare("book"), Some("author_id = 2")).await.unwrap(), Some(3));

    let t = TableRef::bare("book");
    let n = d
        .apply(&[
            Change::Update {
                table: t.clone(),
                key: vec![("rowid".into(), Value::Int(excession_rowid))],
                values: vec![("year".into(), Value::Int(1997))],
            },
            Change::Insert {
                table: t.clone(),
                values: vec![("title".into(), "matter".into()), ("author_id".into(), Value::Int(2))],
            },
        ])
        .await
        .unwrap();
    assert_eq!(n, 2);
    let out = run(
        &d,
        "SELECT year FROM book WHERE title = 'excession' UNION ALL SELECT year FROM book WHERE title = 'matter'",
        None,
    )
    .await;
    let s = rows(&out[0]).snapshot();
    assert_eq!((s.cell(0, 0), s.cell(1, 0)), (Cell::Int(1997), Cell::Int(2000)));
    let bad = d.apply(&[Change::Delete { table: t.clone(), key: vec![("rowid".into(), Value::Int(999))] }]).await;
    assert!(bad.is_err());

    run(&d, "BEGIN", None).await;
    assert!(d.in_transaction());
    run(&d, "ROLLBACK", None).await;
    assert!(!d.in_transaction());

    // Attached databases show up as schemas.
    let other = tmp_path("other.db");
    run(&d, &format!("ATTACH '{other}' AS other; CREATE TABLE other.x (a);"), None).await;
    let cat = d.catalog().await.unwrap();
    assert!(!cat.flat);
    assert!(cat.schemas.iter().any(|s| s.name == "other" && s.count(ObjectKind::Table) == Some(1)));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&other);
}

#[tokio::test]
async fn cancel_interrupts() {
    let d = open(":memory:").await;
    let r = Arc::new(Run::new(None));
    let rc = r.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        rc.cancel.cancel();
    });
    let t0 = Instant::now();
    // An endless computation with no rows to stop at.
    run_statements(
        d.clone(),
        vec!["WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c".into()],
        r.clone(),
        None,
        false,
    )
    .await;
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert!(matches!(r.outcomes().last(), Some(Outcome::Error { .. })));
    let out = run(&d, "SELECT 5", None).await;
    assert_eq!(rows(&out[0]).snapshot().cell(0, 0), Cell::Int(5));
}

#[tokio::test]
async fn throughput() {
    let n: u64 = std::env::var("SAG_BENCH_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let path = tmp_path("bench.db");
    let d = open(&path).await;
    run(
        &d,
        &format!(
            "CREATE TABLE big (id INTEGER PRIMARY KEY, score REAL, name TEXT, even BOOLEAN, seen TEXT, hash TEXT);
             WITH RECURSIVE s(value) AS (SELECT 1 UNION ALL SELECT value + 1 FROM s WHERE value < {n})
             INSERT INTO big SELECT value, value * 1.5, 'customer ' || value, value % 2 = 0, datetime(1700000000 - value, 'unixepoch'), hex(randomblob(16))
             FROM s;"
        ),
        None,
    )
    .await;
    let t0 = Instant::now();
    let out = run(&d, "SELECT * FROM big", None).await;
    let el = t0.elapsed();
    let rs = rows(&out[0]);
    assert_eq!(rs.row_count(), n, "{out:?}");
    eprintln!(
        "sqlite: {n} rows x 6 cols in {el:.2?} ({:.0} rows/s), {} in memory",
        n as f64 / el.as_secs_f64(),
        format::bytes(rs.memory_bytes())
    );
    let _ = std::fs::remove_file(&path);
}
