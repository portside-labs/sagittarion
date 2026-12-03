//! Integration tests against SQL Server. Set `SAG_TEST_MSSQL_URL` (`mssql://user:password@host:port/db`);
//! without it the tests pass without doing anything.
//!
//! ```text
//! docker run -d --name sag-test-mssql -e ACCEPT_EULA=Y -e 'MSSQL_SA_PASSWORD=Sag_Test_Pw1!' -p 11433:1433 \
//!     mcr.microsoft.com/mssql/server:2022-latest
//! SAG_TEST_MSSQL_URL='mssql://sa:Sag_Test_Pw1!@127.0.0.1:11433/master' cargo test -p sag-mssql
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::{
    BrowseRequest, Cell, Change, ConnectionConfig, DbError, DbKind, Driver, ExecContext, ListRequest, NetTarget,
    ObjectKind, ObjectRef, Outcome, Run, SortDir, TableRef, Value, ValueKind, query_values,
};

/// The tests share one database; they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const DB: &str = "sag_test";

fn config() -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_MSSQL_URL").ok().filter(|u| !u.is_empty())?;
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(&url);
    let (userinfo, hostpart) = rest.rsplit_once('@').expect("user@host in SAG_TEST_MSSQL_URL");
    let (user, pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().expect("port")),
        None => (hostport, 1433),
    };
    let mut c = ConnectionConfig::new(DbKind::SqlServer);
    c.host = host.into();
    c.port = port;
    c.user = user.into();
    c.secrets.password = Some(pass.into());
    c.database = db.into();
    Some(c)
}

/// A driver in the test database (created on first use).
async fn driver_with(f: impl FnOnce(&mut ConnectionConfig)) -> Option<Arc<dyn Driver>> {
    let mut c = config()?;
    let admin = sag_mssql::connect(&c, &NetTarget::direct(&c)).await.expect("connect");
    exec(admin.as_ref(), &format!("IF DB_ID(N'{DB}') IS NULL CREATE DATABASE {DB}")).await;
    admin.close().await;
    c.database = DB.into();
    f(&mut c);
    Some(sag_mssql::connect(&c, &NetTarget::direct(&c)).await.expect("connect"))
}

async fn driver() -> Option<Arc<dyn Driver>> {
    driver_with(|_| {}).await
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

async fn scalar(d: &dyn Driver, sql: &str) -> Value {
    query_values(d, sql).await.unwrap_or_else(|e| panic!("{sql}: {e:#}")).remove(0).remove(0)
}

fn affected(r: &Run) -> Option<u64> {
    match &r.outcomes()[0] {
        Outcome::Done { affected, .. } => *affected,
        o => panic!("{o:?}"),
    }
}

/// A query that streams `n` rows.
fn many(n: u64) -> String {
    format!(
        "SELECT TOP ({n}) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n, CONCAT(N'row ', ROW_NUMBER() OVER (ORDER BY \
         (SELECT NULL))) AS label, CAST(1.5 AS float) AS f FROM sys.all_columns a CROSS JOIN sys.all_columns b CROSS JOIN \
         sys.all_columns c"
    )
}

#[tokio::test]
async fn types_streaming_and_errors() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver().await else { return };
    let d = d.as_ref();
    let info = d.info();
    assert!(info.version.starts_with("SQL Server"), "{info:?}");
    assert_eq!(info.database.as_deref(), Some(DB));

    let sql = "SELECT CAST(1 AS tinyint) AS ti, CAST(2 AS smallint) AS si, 3 AS i, CAST(4 AS bigint) AS bi, \
        CAST(1.5 AS real) AS r, CAST(0.1 AS real) AS r2, CAST(2.25 AS float) AS f, CAST(1 AS bit) AS b, \
        CAST(12.34 AS decimal(10,4)) AS d, CAST(-0.05 AS numeric(5,2)) AS n, CAST(123.4567 AS money) AS m, \
        CAST(-5.1 AS smallmoney) AS sm, CAST('2024-01-02' AS date) AS dt, CAST('03:04:05.1234567' AS time) AS t, \
        CAST('2024-01-02 03:04:05.123' AS datetime) AS dtm, CAST('2024-01-02 03:04:29' AS smalldatetime) AS sdt, \
        CAST('2024-01-02 03:04:05.1234567' AS datetime2) AS dt2, \
        CAST('2024-01-02 03:04:05.12 +05:30' AS datetimeoffset(2)) AS dto, \
        CAST('6F9619FF-8B86-D011-B42D-00C04FC964FF' AS uniqueidentifier) AS g, CAST(0x00FF AS varbinary(10)) AS vb, \
        N'héllo' AS nv, CAST('<a>1</a>' AS xml) AS x, NULL AS nul, \
        CAST(12345678901234567890.12345678 AS decimal(38,8)) AS big, CAST(7 AS sql_variant) AS v, \
        CAST('00:00:00' AS time(0)) AS t0, CAST('1753-01-01' AS datetime) AS dmin, \
        CAST('9999-12-31 23:59:59.997' AS datetime) AS dmax, CAST('abc' AS varchar(10)) AS vc, \
        CAST(NULL AS int) AS ni";
    let (r, res) = run(d, sql, None).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!("{:?}", r.outcomes()) };
    let kinds: Vec<ValueKind> = rs.columns.iter().map(|c| c.kind).collect();
    use ValueKind as K;
    assert_eq!(
        kinds,
        vec![
            K::Int,
            K::Int,
            K::Int,
            K::Int,
            K::Float,
            K::Float,
            K::Float,
            K::Bool,
            K::Decimal,
            K::Decimal,
            K::Decimal,
            K::Decimal,
            K::Date,
            K::Time,
            K::Timestamp,
            K::Timestamp,
            K::Timestamp,
            K::Timestamp,
            K::Uuid,
            K::Binary,
            K::Text,
            K::Text,
            K::Int,
            K::Decimal,
            K::Other,
            K::Time,
            K::Timestamp,
            K::Timestamp,
            K::Text,
            K::Int,
        ]
    );
    let s = rs.snapshot();
    let row: Vec<Cell> = (0..rs.columns.len()).map(|c| s.cell(0, c)).collect();
    assert_eq!(
        row,
        vec![
            Cell::Int(1),
            Cell::Int(2),
            Cell::Int(3),
            Cell::Int(4),
            Cell::Float(1.5),
            Cell::Float(0.1),
            Cell::Float(2.25),
            Cell::Bool(true),
            Cell::Text("12.3400"),
            Cell::Text("-0.05"),
            Cell::Text("123.4567"),
            Cell::Text("-5.1000"),
            Cell::Text("2024-01-02"),
            Cell::Text("03:04:05.1234567"),
            Cell::Text("2024-01-02 03:04:05.123"),
            Cell::Text("2024-01-02 03:04:00"),
            Cell::Text("2024-01-02 03:04:05.1234567"),
            Cell::Text("2024-01-02 03:04:05.12 +05:30"),
            Cell::Text("6F9619FF-8B86-D011-B42D-00C04FC964FF"),
            Cell::Bytes(&[0, 255]),
            Cell::Text("héllo"),
            Cell::Text("<a>1</a>"),
            Cell::Null,
            Cell::Text("12345678901234567890.12345678"),
            Cell::Text("7"),
            Cell::Text("00:00:00"),
            Cell::Text("1753-01-01 00:00:00.000"),
            Cell::Text("9999-12-31 23:59:59.997"),
            Cell::Text("abc"),
            Cell::Null,
        ]
    );

    // A big result streams in batches.
    let t0 = Instant::now();
    let (r, res) = run(d, &many(300_000), None).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 300_000);
    assert!(rs.snapshot().batches.len() > 1);
    assert_eq!(rs.snapshot().cell(299_999, 0), Cell::Int(300_000));
    assert_eq!(rs.snapshot().cell(299_999, 1), Cell::Text("row 300000"));
    eprintln!("300k rows in {:?}", t0.elapsed());

    // The row limit stops the server (attention), and the connection is usable straight away.
    let t0 = Instant::now();
    let (r, res) = run(d, &many(50_000_000), Some(1000)).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 1000);
    assert!(rs.status().truncated);
    assert_eq!(scalar(d, "SELECT 41 + 1").await, Value::Int(42));
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());

    // Several result sets from one statement.
    let (r, res) = run(d, "EXEC sp_executesql N'SELECT 1 AS a; SELECT N''x'' AS b'", None).await;
    res.unwrap();
    let outs = r.outcomes();
    assert_eq!(outs.len(), 2, "{outs:?}");
    let Outcome::Rows(b) = &outs[1] else { panic!() };
    assert_eq!(b.columns[0].name, "b");

    // DML counts.
    exec(d, "DROP TABLE IF EXISTS dbo.sag_counts").await;
    let (r, res) = run(d, "CREATE TABLE dbo.sag_counts (a int)", None).await;
    res.unwrap();
    assert_eq!(affected(&r), None);
    let (r, res) = run(d, "INSERT INTO dbo.sag_counts VALUES (1), (2), (3)", None).await;
    res.unwrap();
    assert_eq!(affected(&r), Some(3));
    let (r, res) = run(d, "UPDATE dbo.sag_counts SET a = a + 1 WHERE a >= 2", None).await;
    res.unwrap();
    assert_eq!(affected(&r), Some(2));
    let (r, res) = run(d, "DELETE FROM dbo.sag_counts WHERE a = 99", None).await;
    res.unwrap();
    assert_eq!(affected(&r), Some(0));
    let (r, res) = run(d, "DECLARE @x int = 1", None).await;
    res.unwrap();
    assert_eq!(affected(&r), None);

    // Errors carry the number, SSMS's header and the line.
    let (_, res) = run(d, "SELECT 1\n  SELECT * FROM dbo.sag_nope", None).await;
    let e = res.unwrap_err();
    let db = e.downcast_ref::<DbError>().expect("DbError");
    assert_eq!(db.code.as_deref(), Some("208"));
    assert!(db.message.contains("sag_nope"), "{db:?}");
    assert!(db.detail.as_deref().unwrap().starts_with("Msg 208, Level 16"), "{db:?}");
    assert_eq!(db.position, Some(12));
    let (_, res) = run(d, "SELECT 1/0", None).await;
    let e = res.unwrap_err();
    assert_eq!(e.downcast_ref::<DbError>().unwrap().code.as_deref(), Some("8134"));
    assert_eq!(scalar(d, "SELECT COUNT(*) FROM dbo.sag_counts").await, Value::Int(3));
}

#[tokio::test]
async fn transactions_use_and_cancel() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver().await else { return };
    let d = d.as_ref();
    exec(d, "DROP TABLE IF EXISTS dbo.sag_tx").await;
    exec(d, "CREATE TABLE dbo.sag_tx (a int)").await;
    assert!(!d.in_transaction());
    exec(d, "BEGIN TRANSACTION").await;
    assert!(d.in_transaction());
    exec(d, "INSERT INTO dbo.sag_tx VALUES (1)").await;
    assert_eq!(scalar(d, "SELECT COUNT(*) FROM dbo.sag_tx").await, Value::Int(1));
    exec(d, "ROLLBACK").await;
    assert!(!d.in_transaction());
    assert_eq!(scalar(d, "SELECT COUNT(*) FROM dbo.sag_tx").await, Value::Int(0));

    // USE moves the session, the status bar and the sidebar.
    exec(d, "USE master").await;
    assert_eq!(d.info().database.as_deref(), Some("master"));
    let cat = d.catalog().await.unwrap();
    assert_eq!(cat.default_schema.as_deref(), Some("dbo"));
    assert!(cat.schemas.iter().any(|s| s.name == "sys" && s.system));
    assert!(cat.schemas.iter().any(|s| s.name == "dbo" && !s.system));
    assert!(!cat.schemas.iter().any(|s| s.name == "sag_s"));
    exec(d, &format!("USE {DB}")).await;
    assert_eq!(d.info().database.as_deref(), Some(DB));

    // Cancelling a statement that is waiting on the server.
    let cancel_after = |run: &Arc<Run>, ms: u64| {
        let token = run.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            token.cancel();
        });
    };
    let sql = "WAITFOR DELAY '00:00:20'";
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), sql);
    cancel_after(&r, 300);
    let t0 = Instant::now();
    let res = d.execute(sql, &ctx).await;
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    assert!(format!("{:#}", res.unwrap_err()).contains("Cancelled"));
    assert_eq!(scalar(d, "SELECT 1").await, Value::Int(1));

    // Cancelling while rows stream keeps the rows that arrived.
    let sql = many(50_000_000);
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), &sql);
    cancel_after(&r, 500);
    let t0 = Instant::now();
    let res = d.execute(&sql, &ctx).await;
    assert!(t0.elapsed() < Duration::from_secs(6), "{:?}", t0.elapsed());
    assert!(res.is_err());
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert!(rs.row_count() > 0);
    assert!(rs.status().cancelled);
    assert_eq!(scalar(d, "SELECT 2").await, Value::Int(2));

    // The row limit inside a transaction reads the rest instead of risking the session on an attention.
    exec(d, "BEGIN TRANSACTION").await;
    exec(d, "INSERT INTO dbo.sag_tx VALUES (5)").await;
    let (r, res) = run(d, &many(200_000), Some(1000)).await;
    res.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 1000);
    assert!(rs.status().truncated);
    assert!(d.in_transaction());
    assert_eq!(scalar(d, "SELECT COUNT(*) FROM dbo.sag_tx").await, Value::Int(1));

    // A cancel inside a transaction stops only the statement when the server's acknowledgement can be read;
    // otherwise the connection is re-opened and the driver says the transaction is gone.
    let sql = "WAITFOR DELAY '00:00:20'";
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), sql);
    cancel_after(&r, 300);
    assert!(d.execute(sql, &ctx).await.is_err());
    if d.in_transaction() {
        assert_eq!(scalar(d, "SELECT COUNT(*) FROM dbo.sag_tx").await, Value::Int(1));
        exec(d, "ROLLBACK").await;
    } else {
        assert!(r.notices().iter().any(|n| n.contains("rolled back")), "{:?}", r.notices());
        assert_eq!(scalar(d, "SELECT COUNT(*) FROM dbo.sag_tx").await, Value::Int(0));
    }
    assert!(!d.in_transaction());

    // Temporary tables survive the row limit too.
    exec(d, "CREATE TABLE #keep (a int)").await;
    let (r, res) = run(d, &many(200_000), Some(10)).await;
    res.unwrap();
    assert_eq!(r.outcomes().len(), 1);
    assert_eq!(scalar(d, "SELECT COUNT(*) FROM #keep").await, Value::Int(0));

    // Cancel through the driver (what the app does when the run does not stop by itself).
    let sql = "WAITFOR DELAY '00:00:20'";
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), sql);
    let t0 = Instant::now();
    let (res, _) = tokio::join!(d.execute(sql, &ctx), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        d.cancel();
    });
    assert!(res.is_err());
    assert!(t0.elapsed() < Duration::from_secs(4));
    assert_eq!(scalar(d, "SELECT 3").await, Value::Int(3));
}

#[tokio::test]
async fn metadata_browse_and_apply() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver().await else { return };
    let d = d.as_ref();
    for sql in [
        "DROP VIEW IF EXISTS sag_s.v",
        "DROP PROCEDURE IF EXISTS sag_s.p",
        "DROP FUNCTION IF EXISTS sag_s.f",
        "DROP SEQUENCE IF EXISTS sag_s.seq",
        "DROP TABLE IF EXISTS sag_s.child",
        "DROP TABLE IF EXISTS sag_s.parent",
        "DROP TABLE IF EXISTS sag_s.nopk",
        "IF SCHEMA_ID(N'sag_s') IS NULL EXEC (N'CREATE SCHEMA sag_s')",
        "CREATE TABLE sag_s.parent (id int IDENTITY(1,1) NOT NULL CONSTRAINT pk_parent PRIMARY KEY, \
         name nvarchar(50) NOT NULL CONSTRAINT df_parent_name DEFAULT (N'x'), price decimal(10,2) NULL, \
         doubled AS (id * 2), created datetime2(3) NOT NULL DEFAULT SYSUTCDATETIME(), \
         CONSTRAINT ck_price CHECK (price >= 0))",
        "CREATE UNIQUE INDEX ix_parent_name ON sag_s.parent (name) INCLUDE (price)",
        "CREATE TABLE sag_s.child (id int NOT NULL, parent_id int NOT NULL CONSTRAINT fk_child_parent \
         REFERENCES sag_s.parent (id) ON DELETE CASCADE, note nvarchar(max) NULL, \
         CONSTRAINT pk_child PRIMARY KEY (id, parent_id))",
        "CREATE TABLE sag_s.nopk (a nvarchar(10) NULL, b int NULL)",
        "CREATE VIEW sag_s.v AS SELECT name FROM sag_s.parent",
        "CREATE TRIGGER sag_s.trg ON sag_s.parent AFTER INSERT, UPDATE AS BEGIN SET NOCOUNT ON; END",
        "CREATE PROCEDURE sag_s.p AS SELECT 1 AS one",
        "CREATE FUNCTION sag_s.f (@x int) RETURNS int AS BEGIN RETURN @x + 1 END",
        "CREATE SEQUENCE sag_s.seq AS bigint START WITH 10 INCREMENT BY 5",
        "INSERT INTO sag_s.parent (name, price) VALUES (N'one', 1.50), (N'two', 2.25), (N'three', NULL)",
        "INSERT INTO sag_s.nopk VALUES (N'x', 1), (N'x', 1), (N'y', 2)",
    ] {
        exec(d, sql).await;
    }

    let cat = d.catalog().await.unwrap();
    assert!(!cat.flat);
    let s = cat.schemas.iter().find(|s| s.name == "sag_s").expect("schema");
    assert!(!s.system);
    assert_eq!(s.count(ObjectKind::Table), Some(3));
    assert_eq!(s.count(ObjectKind::View), Some(1));
    assert_eq!(s.count(ObjectKind::Procedure), Some(1));
    assert_eq!(s.count(ObjectKind::Function), Some(1));
    assert_eq!(s.count(ObjectKind::Trigger), Some(1));
    assert_eq!(s.count(ObjectKind::Sequence), Some(1));
    assert!(cat.schemas.iter().any(|s| s.name == "db_owner" && s.system));

    let list = |kind, filter: Option<&str>| ListRequest {
        schema: Some("sag_s".into()),
        kind: Some(kind),
        filter: filter.map(Into::into),
        limit: None,
    };
    let tables = d.list_objects(&list(ObjectKind::Table, Some("PAR"))).await.unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].name, "parent");
    assert_eq!(tables[0].row_estimate, Some(3));
    let trg = d.list_objects(&list(ObjectKind::Trigger, None)).await.unwrap();
    assert_eq!(trg[0].name, "trg");
    assert_eq!(trg[0].table.as_deref(), Some("parent"));
    let f = d.list_objects(&list(ObjectKind::Function, None)).await.unwrap();
    assert_eq!(f[0].detail.as_deref(), Some("scalar"));
    let idx = d.list_objects(&list(ObjectKind::Index, Some("ix_"))).await.unwrap();
    assert_eq!(idx[0].name, "ix_parent_name");
    assert_eq!(idx[0].table.as_deref(), Some("parent"));
    let sys = d
        .list_objects(&ListRequest {
            schema: Some("sys".into()),
            kind: Some(ObjectKind::View),
            filter: Some("objects".into()),
            limit: Some(5),
        })
        .await
        .unwrap();
    assert!(sys.iter().any(|o| o.name == "objects"), "{sys:?}");

    let p = d.table_details(&TableRef::new(Some("sag_s"), "parent")).await.unwrap();
    assert_eq!(p.kind, Some(ObjectKind::Table));
    assert_eq!(p.primary_key, vec!["id"]);
    assert_eq!(p.rowid, None);
    let id = p.column("id").unwrap();
    assert!(id.read_only);
    assert_eq!(id.pk, Some(1));
    assert_eq!(id.extra.as_deref(), Some("identity(1,1)"));
    let name = p.column("name").unwrap();
    assert!(!name.nullable);
    assert_eq!(name.data_type, "nvarchar(50)");
    assert_eq!(name.default.as_deref(), Some("(N'x')"));
    let price = p.column("price").unwrap();
    assert_eq!(price.data_type, "decimal(10,2)");
    assert_eq!(price.kind, ValueKind::Decimal);
    assert!(p.column("doubled").unwrap().read_only);
    assert_eq!(p.column("created").unwrap().data_type, "datetime2(3)");
    assert!(p.indexes.iter().any(|i| i.name == "pk_parent" && i.primary));
    let ix = p.indexes.iter().find(|i| i.name == "ix_parent_name").unwrap();
    assert!(ix.unique);
    assert_eq!(ix.columns, vec!["name"]);
    assert!(ix.definition.as_deref().unwrap().contains("INCLUDE ([price])"), "{ix:?}");
    assert_eq!(p.triggers.len(), 1);
    assert_eq!(p.triggers[0].timing.as_deref(), Some("AFTER INSERT, UPDATE"));
    let ddl = p.ddl.as_deref().unwrap();
    assert!(ddl.starts_with("CREATE TABLE [sag_s].[parent] ("), "{ddl}");
    assert!(ddl.contains("[id] int IDENTITY(1,1) NOT NULL"), "{ddl}");
    assert!(ddl.contains("CONSTRAINT [ck_price] CHECK"), "{ddl}");
    assert!(ddl.contains("CREATE UNIQUE NONCLUSTERED INDEX [ix_parent_name]"), "{ddl}");
    assert_eq!(p.row_estimate, Some(3));

    let c = d.table_details(&TableRef::new(Some("sag_s"), "child")).await.unwrap();
    assert_eq!(c.primary_key, vec!["id", "parent_id"]);
    assert_eq!(c.foreign_keys.len(), 1);
    let fk = &c.foreign_keys[0];
    assert_eq!(fk.columns, vec!["parent_id"]);
    assert_eq!(fk.ref_table.schema.as_deref(), Some("sag_s"));
    assert_eq!(fk.ref_table.name, "parent");
    assert_eq!(fk.ref_columns, vec!["id"]);
    assert_eq!(fk.on_delete.as_deref(), Some("CASCADE"));
    assert_eq!(c.column("note").unwrap().data_type, "nvarchar(max)");

    let n = d.table_details(&TableRef::new(Some("sag_s"), "nopk")).await.unwrap();
    assert!(n.primary_key.is_empty());
    assert!(n.key_columns().is_empty());
    let v = d.table_details(&TableRef::new(Some("sag_s"), "v")).await.unwrap();
    assert!(v.is_view());
    assert!(v.ddl.as_deref().unwrap().starts_with("CREATE VIEW sag_s.v"));
    assert!(d.table_details(&TableRef::new(Some("sag_s"), "missing")).await.is_err());

    let def = |kind, name: &str, table: Option<&str>| ObjectRef {
        kind: Some(kind),
        schema: Some("sag_s".into()),
        name: name.into(),
        table: table.map(Into::into),
        detail: None,
    };
    let src = d.definition(&def(ObjectKind::Procedure, "p", None)).await.unwrap().unwrap();
    assert!(src.starts_with("CREATE PROCEDURE sag_s.p"));
    let src = d.definition(&def(ObjectKind::Function, "f", None)).await.unwrap().unwrap();
    assert!(src.starts_with("CREATE FUNCTION sag_s.f"));
    let src = d.definition(&def(ObjectKind::Trigger, "trg", Some("parent"))).await.unwrap().unwrap();
    assert!(src.starts_with("CREATE TRIGGER sag_s.trg"));
    let src = d.definition(&def(ObjectKind::Sequence, "seq", None)).await.unwrap().unwrap();
    assert!(src.starts_with("CREATE SEQUENCE [sag_s].[seq] AS bigint\n    START WITH 10\n    INCREMENT BY 5"), "{src}");
    let src = d.definition(&def(ObjectKind::Index, "ix_parent_name", Some("parent"))).await.unwrap().unwrap();
    assert!(src.starts_with("CREATE UNIQUE NONCLUSTERED INDEX [ix_parent_name] ON [sag_s].[parent] ([name] ASC)"));

    // Browsing pages with OFFSET … FETCH.
    let browse = |order: Vec<(String, SortDir)>, offset, limit, filter: Option<&str>| BrowseRequest {
        table: TableRef::new(Some("sag_s"), "parent"),
        offset,
        limit,
        order_by: order,
        filter: filter.map(Into::into),
        key_columns: p.key_columns(),
        rowid: None,
    };
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), "");
    let info = d.browse(&browse(vec![("id".into(), SortDir::Desc)], 1, Some(1), None), &ctx).await.unwrap();
    assert!(info.sql.ends_with("ORDER BY id DESC OFFSET 1 ROWS FETCH NEXT 1 ROWS ONLY"), "{}", info.sql);
    assert_eq!(info.key, vec![("id".to_string(), 0)]);
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 1);
    assert_eq!(rs.snapshot().cell(0, 1), Cell::Text("two"));
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), "");
    d.browse(&browse(vec![], 0, Some(100), Some("price IS NOT NULL")), &ctx).await.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 2);
    let r = Arc::new(Run::default());
    let ctx = ExecContext::new(r.clone(), "");
    d.browse(&browse(vec![], 2, None, None), &ctx).await.unwrap();
    let Outcome::Rows(rs) = &r.outcomes()[0] else { panic!() };
    assert_eq!(rs.row_count(), 1);
    assert_eq!(d.count(&TableRef::new(Some("sag_s"), "parent"), Some("price > 2")).await.unwrap(), Some(1));

    // apply: one transaction; each change must touch exactly one row (the trigger on parent must not matter).
    let parent = TableRef::new(Some("sag_s"), "parent");
    let applied = d
        .apply(&[
            Change::Update {
                table: parent.clone(),
                key: vec![("id".into(), Value::Int(1))],
                values: vec![("name".into(), Value::Text("uno".into())), ("price".into(), Value::Text("9.99".into()))],
            },
            Change::Insert {
                table: TableRef::new(Some("sag_s"), "child"),
                values: vec![
                    ("id".into(), Value::Int(1)),
                    ("parent_id".into(), Value::Int(1)),
                    ("note".into(), Value::Text("it's".into())),
                ],
            },
            Change::Insert { table: parent.clone(), values: vec![("name".into(), Value::Text("four".into()))] },
        ])
        .await
        .unwrap();
    assert_eq!(applied, 3);
    assert_eq!(scalar(d, "SELECT price FROM sag_s.parent WHERE id = 1").await, Value::Text("9.99".into()));
    assert_eq!(scalar(d, "SELECT note FROM sag_s.child").await, Value::Text("it's".into()));
    let err = d
        .apply(&[
            Change::Update {
                table: parent.clone(),
                key: vec![("id".into(), Value::Int(2))],
                values: vec![("name".into(), Value::Text("should roll back".into()))],
            },
            // Matches two rows: fails and undoes the first change.
            Change::Delete {
                table: TableRef::new(Some("sag_s"), "nopk"),
                key: vec![("a".into(), Value::Text("x".into()))],
            },
        ])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("2 rows"), "{err:#}");
    assert!(!d.in_transaction());
    assert_eq!(scalar(d, "SELECT name FROM sag_s.parent WHERE id = 2").await, Value::Text("two".into()));
    assert_eq!(scalar(d, "SELECT COUNT(*) FROM sag_s.nopk").await, Value::Int(3));
    // A server error inside apply rolls back too.
    let err = d
        .apply(&[
            Change::Update {
                table: parent.clone(),
                key: vec![("id".into(), Value::Int(2))],
                values: vec![("name".into(), Value::Text("nope".into()))],
            },
            Change::Update {
                table: parent.clone(),
                key: vec![("id".into(), Value::Int(3))],
                values: vec![("price".into(), Value::Int(-1))],
            },
        ])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("ck_price"), "{err:#}");
    assert_eq!(scalar(d, "SELECT name FROM sag_s.parent WHERE id = 2").await, Value::Text("two".into()));

    // Inside the user's transaction, apply uses a savepoint and leaves the transaction to the user.
    exec(d, "BEGIN TRANSACTION").await;
    let applied = d
        .apply(&[Change::Update {
            table: parent.clone(),
            key: vec![("id".into(), Value::Int(2))],
            values: vec![("name".into(), Value::Text("dos".into()))],
        }])
        .await
        .unwrap();
    assert_eq!(applied, 1);
    assert!(d.in_transaction());
    let bad = d
        .apply(&[Change::Delete {
            table: TableRef::new(Some("sag_s"), "nopk"),
            key: vec![("a".into(), Value::Text("x".into()))],
        }])
        .await;
    assert!(bad.is_err());
    assert!(d.in_transaction());
    assert_eq!(scalar(d, "SELECT name FROM sag_s.parent WHERE id = 2").await, Value::Text("dos".into()));
    exec(d, "ROLLBACK").await;
    assert_eq!(scalar(d, "SELECT name FROM sag_s.parent WHERE id = 2").await, Value::Text("two".into()));
}

#[tokio::test]
async fn read_only_connections() {
    let _serial = SERIAL.lock().await;
    let Some(d) = driver_with(|c| c.read_only = true).await else { return };
    let d = d.as_ref();
    assert!(!d.capabilities().edit);
    for sql in ["CREATE TABLE dbo.sag_ro (a int)", "SELECT 1 AS a INTO #t", "EXEC dbo.anything"] {
        let (_, res) = run(d, sql, None).await;
        assert!(format!("{:#}", res.unwrap_err()).contains("read-only"), "{sql}");
    }
    assert_eq!(scalar(d, "SELECT 5").await, Value::Int(5));
    assert!(d.apply(&[Change::Delete { table: TableRef::bare("t"), key: vec![] }]).await.is_err());
}
