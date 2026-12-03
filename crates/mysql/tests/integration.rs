//! Tests against real servers. Set `SAG_TEST_MYSQL_URL` and/or `SAG_TEST_MARIADB_URL` to
//! `mysql://user:password@host:port/database`; every test runs against each server that is set and passes
//! without doing anything when neither is.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::{
    Cell, Change, ColumnSource, ConnectionConfig, DbError, DbKind, Driver, ExecContext, ListRequest, NetTarget,
    ObjectKind, ObjectRef, Outcome, Run, TableRef, Value, ValueKind, query_values,
};

fn config(var: &str, kind: DbKind) -> Option<(ConnectionConfig, NetTarget)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(&url);
    let (auth, rest) = match rest.rsplit_once('@') {
        Some((a, r)) => (Some(a), r),
        None => (None, rest),
    };
    let (hostport, db) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (hostport.to_string(), 3306),
    };
    let mut c = ConnectionConfig::new(kind);
    c.host = host;
    c.port = port;
    c.database = db.to_string();
    if let Some(a) = auth {
        let (u, p) = a.split_once(':').unwrap_or((a, ""));
        c.user = u.to_string();
        c.secrets.password = Some(p.to_string());
    }
    let t = NetTarget::direct(&c);
    Some((c, t))
}

fn configs() -> Vec<(ConnectionConfig, NetTarget)> {
    [("SAG_TEST_MYSQL_URL", DbKind::MySql), ("SAG_TEST_MARIADB_URL", DbKind::MariaDb)]
        .into_iter()
        .filter_map(|(v, k)| config(v, k))
        .collect()
}

/// A driver per configured server.
async fn drivers() -> Vec<Arc<dyn Driver>> {
    let mut out = Vec::new();
    for (c, t) in configs() {
        out.push(sag_mysql::connect(&c, &t).await.unwrap_or_else(|e| panic!("connect {}: {e:#}", c.target())));
    }
    out
}

async fn run_ctx(d: &Arc<dyn Driver>, sql: &str, max_rows: Option<u64>) -> (Arc<Run>, anyhow::Result<()>) {
    let run = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run.clone(), sql);
    ctx.max_rows = max_rows;
    let res = d.execute(sql, &ctx).await;
    (run, res)
}

/// The database the URL names, which the tests create their tables in.
fn database(d: &Arc<dyn Driver>) -> String {
    d.info().database.clone().expect("the test URL names a database")
}

async fn exec(d: &Arc<dyn Driver>, sql: &str) {
    let (_, res) = run_ctx(d, sql, None).await;
    res.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
}

fn rows(run: &Run) -> Vec<Arc<sag_core::ResultSet>> {
    run.outcomes().into_iter().filter_map(|o| if let Outcome::Rows(r) = o { Some(r) } else { None }).collect()
}

fn label(d: &Arc<dyn Driver>) -> String {
    d.info().version
}

/// A 1000-row table of numbers 0..999, for building big results with cross joins.
async fn numbers(d: &Arc<dyn Driver>) {
    exec(d, "CREATE TABLE IF NOT EXISTS sag_it_k (n INT NOT NULL PRIMARY KEY)").await;
    let digits = "(SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 \
                  UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";
    exec(
        d,
        &format!(
            "INSERT IGNORE INTO sag_it_k SELECT a.d + 10 * b.d + 100 * c.d FROM {digits} a, {digits} b, {digits} c"
        ),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connects_and_reports_version() {
    for (c, t) in configs() {
        let d = sag_mysql::connect(&c, &t).await.unwrap();
        let info = d.info();
        let expect = if c.kind == DbKind::MariaDb { "MariaDB " } else { "MySQL " };
        assert!(info.version.starts_with(expect), "{}", info.version);
        assert_eq!(d.kind(), c.kind);
        assert_eq!(info.database.as_deref(), Some(c.database.as_str()));
        let caps = d.capabilities();
        assert!(caps.edit && caps.transactions);
        assert_eq!(caps.object_kinds.contains(&ObjectKind::Sequence), c.kind == DbKind::MariaDb);
        println!("{}: {:?}", info.version, info.details);
        d.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_results() {
    for d in drivers().await {
        let db = database(&d);
        exec(&d, "DROP TABLE IF EXISTS sag_it_types").await;
        exec(
            &d,
            "CREATE TABLE sag_it_types (id INT NOT NULL PRIMARY KEY, ti TINYINT, ui INT UNSIGNED, bu BIGINT UNSIGNED, \
             f FLOAT, dbl DOUBLE, dec1 DECIMAL(20,3), b1 BIT(1), b16 BIT(16), e ENUM('a','b'), st SET('x','y'), \
             dt DATETIME(3), dd DATE, tm TIME, yr YEAR, j JSON, vc VARCHAR(20), bn VARBINARY(10), bl BLOB, tx TEXT)",
        )
        .await;
        exec(
            &d,
            "INSERT INTO sag_it_types VALUES (1, -5, 4000000000, 18446744073709551615, 1.5, 2.25, \
             12345678901234567.891, b'1', b'0000000100000000', 'b', 'x,y', '2024-02-29 12:34:56.789', '2024-02-29', \
             '-12:34:56', 2024, '{\"a\": 1}', 'héllo', X'00FF', X'DEADBEEF', 'tab\\there'), \
             (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
             NULL, NULL)",
        )
        .await;
        let (r, res) = run_ctx(&d, "SELECT * FROM sag_it_types ORDER BY id", None).await;
        res.unwrap();
        let rs = &rows(&r)[0];
        let s = rs.snapshot();
        let col = |name: &str| rs.columns.iter().position(|c| c.name == name).unwrap();
        let kind = |name: &str| rs.columns[col(name)].kind;
        let cell = |name: &str| s.cell(0, col(name));
        let v = label(&d);
        assert_eq!(cell("id"), Cell::Int(1), "{v}");
        assert_eq!(cell("ti"), Cell::Int(-5));
        assert_eq!(cell("ui"), Cell::Int(4_000_000_000));
        assert_eq!(cell("bu"), Cell::UInt(u64::MAX));
        assert_eq!(cell("f"), Cell::Float(1.5));
        assert_eq!(cell("dbl"), Cell::Float(2.25));
        assert_eq!(cell("dec1"), Cell::Text("12345678901234567.891"));
        assert_eq!(kind("dec1"), ValueKind::Decimal);
        assert_eq!(cell("b1"), Cell::Bool(true));
        assert_eq!(kind("b1"), ValueKind::Bool);
        assert_eq!(cell("b16"), Cell::UInt(256));
        assert_eq!(cell("e"), Cell::Text("b"));
        assert_eq!(cell("st"), Cell::Text("x,y"));
        assert_eq!(cell("dt"), Cell::Text("2024-02-29 12:34:56.789"));
        assert_eq!(kind("dt"), ValueKind::Timestamp);
        assert_eq!(cell("dd"), Cell::Text("2024-02-29"));
        assert_eq!(kind("dd"), ValueKind::Date);
        assert_eq!(cell("tm"), Cell::Text("-12:34:56"));
        assert_eq!(kind("tm"), ValueKind::Time);
        assert_eq!(cell("yr"), Cell::Int(2024));
        // MariaDB's JSON is LONGTEXT; the server sends the text as written.
        match cell("j") {
            Cell::Text(t) => assert!(t.contains("\"a\": 1") || t.contains("\"a\":1"), "{t}"),
            other => panic!("{other:?}"),
        }
        if d.kind() == DbKind::MySql {
            assert_eq!(kind("j"), ValueKind::Json);
        }
        assert_eq!(cell("vc"), Cell::Text("héllo"));
        assert_eq!(cell("bn"), Cell::Bytes(&[0, 255]));
        assert_eq!(kind("bn"), ValueKind::Binary);
        assert_eq!(cell("bl"), Cell::Bytes(&[0xDE, 0xAD, 0xBE, 0xEF]));
        assert_eq!(cell("tx"), Cell::Text("tab\there"));
        assert_eq!(kind("tx"), ValueKind::Text);
        for c in &rs.columns {
            assert_eq!(s.cell(1, col(&c.name)).is_null(), c.name != "id", "{}", c.name);
        }
        let id = &rs.columns[col("id")];
        assert_eq!(id.nullable, Some(false));
        assert_eq!(
            id.source,
            Some(ColumnSource { table: TableRef::new(Some(db.as_str()), "sag_it_types"), column: "id".into() })
        );
        assert!(rs.columns[col("ti")].nullable.unwrap());

        // Expressions: no source; numeric literals typed.
        let (r, res) =
            run_ctx(&d, "SELECT 1 + 1 AS two, 1.5 AS dec_lit, 1e0 AS dbl_lit, NULL AS nothing, X'01' AS b", None).await;
        res.unwrap();
        let rs = &rows(&r)[0];
        let s = rs.snapshot();
        assert_eq!(s.cell(0, 0), Cell::Int(2));
        assert_eq!(s.cell(0, 1), Cell::Text("1.5"));
        assert_eq!(rs.columns[1].kind, ValueKind::Decimal);
        assert_eq!(s.cell(0, 2), Cell::Float(1.0));
        assert!(s.cell(0, 3).is_null());
        assert_eq!(s.cell(0, 4), Cell::Bytes(&[1]));
        assert!(rs.columns[0].source.is_none());
        exec(&d, "DROP TABLE sag_it_types").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn statements_without_rows_and_several_results() {
    for d in drivers().await {
        let db = database(&d);
        let v = label(&d);
        exec(&d, "DROP TABLE IF EXISTS sag_it_dml").await;
        exec(&d, "CREATE TABLE sag_it_dml (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(10))").await;
        let (r, res) = run_ctx(&d, "INSERT INTO sag_it_dml (name) VALUES ('a'), ('b'), ('c')", None).await;
        res.unwrap();
        match &r.outcomes()[..] {
            [Outcome::Done { affected: Some(3), message: Some(m), .. }] => {
                assert!(m.contains("Records: 3") && m.contains("last insert id 1"), "{v}: {m}")
            }
            other => panic!("{v}: {other:?}"),
        }
        // Rows matched, not rows changed (CLIENT_FOUND_ROWS).
        let (r, res) = run_ctx(&d, "UPDATE sag_it_dml SET name = 'a' WHERE id <= 2", None).await;
        res.unwrap();
        assert!(matches!(&r.outcomes()[..], [Outcome::Done { affected: Some(2), .. }]), "{v}: {:?}", r.outcomes());

        // A warning becomes a notice.
        let (r, res) = run_ctx(&d, "INSERT IGNORE INTO sag_it_dml (id, name) VALUES (1, 'dup')", None).await;
        res.unwrap();
        assert!(r.notices().iter().any(|n| n.contains("1062")), "{v}: {:?}", r.notices());

        exec(&d, "DROP PROCEDURE IF EXISTS sag_it_proc").await;
        exec(&d, "CREATE PROCEDURE sag_it_proc() BEGIN SELECT 1 AS a; SELECT 'x' AS b, 2 AS c; END").await;
        let (r, res) = run_ctx(&d, "CALL sag_it_proc()", None).await;
        res.unwrap();
        let sets = rows(&r);
        assert_eq!(sets.len(), 2, "{v}: {:?}", r.outcomes());
        assert_eq!(r.outcomes().len(), 2, "{v}: no extra outcome for the CALL's final OK");
        assert_eq!(sets[1].snapshot().cell(0, 0), Cell::Text("x"));
        assert_eq!(sets[1].columns[1].name, "c");

        // Multi-statement text: each result is recorded.
        let (r, res) = run_ctx(&d, "SELECT 1; DO 1; SELECT 2", None).await;
        res.unwrap();
        assert_eq!(r.outcomes().len(), 3, "{v}: {:?}", r.outcomes());

        // USE follows the session's database.
        exec(&d, "USE mysql").await;
        assert_eq!(d.info().database.as_deref(), Some("mysql"));
        let cat = d.catalog().await.unwrap();
        assert_eq!(cat.default_schema.as_deref(), Some("mysql"));
        exec(&d, &format!("USE `{db}`")).await;
        assert_eq!(d.info().database.as_deref(), Some(db.as_str()));
        exec(&d, "DROP PROCEDURE sag_it_proc").await;
        exec(&d, "DROP TABLE sag_it_dml").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_carry_code_and_position() {
    for d in drivers().await {
        let v = label(&d);
        let (_, res) = run_ctx(&d, "SELECT * FROM sag_it_does_not_exist", None).await;
        let e = res.unwrap_err();
        let db = e.downcast_ref::<DbError>().expect("a DbError");
        assert_eq!(db.code.as_deref(), Some("1146 (42S02)"), "{v}");
        let sql = "SELECT *\n  FRM sag_it_x";
        let (_, res) = run_ctx(&d, sql, None).await;
        let e = res.unwrap_err();
        let db = e.downcast_ref::<DbError>().expect("a DbError");
        assert_eq!(db.code.as_deref(), Some("1064 (42000)"), "{v}");
        assert_eq!(db.position, Some(12), "{v}: {}", db.message);
        // An error in a later statement of a multi-statement text keeps the earlier results.
        let (r, res) = run_ctx(&d, "SELECT 1; SELECT * FROM sag_it_does_not_exist", None).await;
        assert!(res.is_err());
        assert_eq!(rows(&r).len(), 1);
        // The session still works.
        let v = query_values(d.as_ref(), "SELECT 7").await.unwrap();
        assert_eq!(v, vec![vec![Value::Int(7)]]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn row_limit_stops_and_kills() {
    for d in drivers().await {
        let v = label(&d);
        numbers(&d).await;
        // A billion rows.
        let sql = "SELECT a.n, b.n, c.n FROM sag_it_k a, sag_it_k b, sag_it_k c";
        let t0 = Instant::now();
        let (r, res) = run_ctx(&d, sql, Some(1000)).await;
        res.unwrap();
        let rs = &rows(&r)[0];
        assert_eq!(rs.row_count(), 1000);
        let st = rs.status();
        assert!(st.finished && st.truncated && !st.cancelled, "{v}: {st:?}");
        assert!(t0.elapsed() < Duration::from_secs(5), "{v}: took {:?}", t0.elapsed());
        // The KILL never reaches the next statement.
        for i in 0..5 {
            let out = query_values(d.as_ref(), &format!("SELECT {i}")).await.unwrap();
            assert_eq!(out, vec![vec![Value::Int(i)]], "{v}");
        }
        // A small result under the limit is not marked truncated.
        let (r, res) = run_ctx(&d, "SELECT n FROM sag_it_k WHERE n < 10", Some(10)).await;
        res.unwrap();
        let st = rows(&r)[0].status();
        assert!(!st.truncated, "{v}: {st:?}");
        let (r, res) = run_ctx(&d, "SELECT n FROM sag_it_k WHERE n < 11", Some(10)).await;
        res.unwrap();
        let st = rows(&r)[0].status();
        assert!(st.truncated, "{v}: {st:?}");
        println!("{v}: limit of 1000 rows out of 1e9 in {:?}", t0.elapsed());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stops_a_running_query() {
    for d in drivers().await {
        let v = label(&d);
        numbers(&d).await;
        // Cancelling the run's token while rows stream.
        let run = Arc::new(Run::default());
        let sql = "SELECT a.n, b.n, c.n FROM sag_it_k a, sag_it_k b, sag_it_k c";
        let ctx = ExecContext::new(run.clone(), sql);
        let token = run.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            token.cancel();
        });
        let t0 = Instant::now();
        let res = d.execute(sql, &ctx).await;
        assert!(t0.elapsed() < Duration::from_secs(3), "{v}: {:?}", t0.elapsed());
        res.unwrap();
        let rs = &rows(&run)[0];
        assert!(rs.row_count() > 0);
        assert!(rs.status().cancelled, "{v}: {:?}", rs.status());

        // Cancelling a statement that sends nothing (the token, then Driver::cancel).
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run.clone(), "SELECT SLEEP(30)");
        let token = run.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            token.cancel();
        });
        let t0 = Instant::now();
        let _ = d.execute("SELECT SLEEP(30)", &ctx).await;
        assert!(t0.elapsed() < Duration::from_secs(3), "{v}: {:?}", t0.elapsed());

        let d2 = d.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            d2.cancel();
        });
        let t0 = Instant::now();
        let (r, res) = run_ctx(&d, "SELECT SLEEP(30) AS s", None).await;
        assert!(t0.elapsed() < Duration::from_secs(3), "{v}: {:?}", t0.elapsed());
        // An interrupted SLEEP returns 1.
        if res.is_ok() {
            assert_eq!(rows(&r)[0].snapshot().cell(0, 0), Cell::Int(1));
        }
        let out = query_values(d.as_ref(), "SELECT 1").await.unwrap();
        assert_eq!(out, vec![vec![Value::Int(1)]], "{v}: the session survives");
    }
}

/// `run_statements` drops a statement's future when it does not stop within a grace period after a cancel.
#[tokio::test(flavor = "multi_thread")]
async fn abandoned_statement_is_recovered() {
    for d in drivers().await {
        let v = label(&d);
        numbers(&d).await;
        exec(&d, "SET @sag_marker = 42").await;
        for call_cancel in [true, false] {
            let run = Arc::new(Run::default());
            let sql = "SELECT a.n, b.n, c.n FROM sag_it_k a, sag_it_k b, sag_it_k c";
            let ctx = ExecContext::new(run.clone(), sql);
            let dropped = tokio::time::timeout(Duration::from_millis(300), d.execute(sql, &ctx)).await;
            assert!(dropped.is_err(), "still streaming");
            if call_cancel {
                d.cancel();
            }
            let t0 = Instant::now();
            let out = query_values(d.as_ref(), "SELECT @sag_marker").await.unwrap();
            assert_eq!(out, vec![vec![Value::Int(42)]], "{v}: same session");
            assert!(t0.elapsed() < Duration::from_secs(3), "{v}: {:?}", t0.elapsed());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata() {
    for d in drivers().await {
        let db = database(&d);
        let v = label(&d);
        let mariadb = d.kind() == DbKind::MariaDb;
        for sql in [
            "DROP VIEW IF EXISTS sag_it_meta_v",
            "DROP TABLE IF EXISTS sag_it_meta_child",
            "DROP TABLE IF EXISTS sag_it_meta",
            "DROP FUNCTION IF EXISTS sag_it_meta_f",
            "DROP PROCEDURE IF EXISTS sag_it_meta_p",
            "DROP EVENT IF EXISTS sag_it_meta_e",
            "CREATE TABLE sag_it_meta (id INT AUTO_INCREMENT, code VARCHAR(20) NOT NULL DEFAULT 'x', \
               total INT AS (CHAR_LENGTH(code) * 2) STORED, created TIMESTAMP DEFAULT CURRENT_TIMESTAMP, \
               PRIMARY KEY (id, code), UNIQUE KEY uq_code (code), KEY ix_prefix (code(5), id)) \
               COMMENT 'meta table'",
            "CREATE TABLE sag_it_meta_child (id INT PRIMARY KEY, mid INT, mcode VARCHAR(20), \
               CONSTRAINT fk_meta FOREIGN KEY (mid, mcode) REFERENCES sag_it_meta (id, code) ON DELETE CASCADE)",
            "CREATE TRIGGER sag_it_meta_t BEFORE INSERT ON sag_it_meta FOR EACH ROW SET NEW.code = UPPER(NEW.code)",
            "CREATE VIEW sag_it_meta_v AS SELECT id, code FROM sag_it_meta",
            "CREATE FUNCTION sag_it_meta_f(x INT) RETURNS INT DETERMINISTIC RETURN x + 1",
            "CREATE PROCEDURE sag_it_meta_p() SELECT 1",
            "CREATE EVENT sag_it_meta_e ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1",
        ] {
            exec(&d, sql).await;
        }
        let t0 = Instant::now();
        let cat = d.catalog().await.unwrap();
        let catalog_time = t0.elapsed();
        let s = cat.schemas.iter().find(|s| s.name == db).expect("the test database is listed");
        assert!(!s.system);
        assert!(s.count(ObjectKind::Table).unwrap() >= 2, "{v}: {s:?}");
        assert!(s.count(ObjectKind::View).unwrap() >= 1);
        assert!(s.count(ObjectKind::Function).unwrap() >= 1);
        assert!(s.count(ObjectKind::Procedure).unwrap() >= 1);
        assert!(s.count(ObjectKind::Trigger).unwrap() >= 1);
        assert!(s.count(ObjectKind::Other).unwrap() >= 1, "events");
        assert!(cat.schemas.iter().any(|s| s.name == "mysql" && s.system));
        assert!(cat.schemas.iter().any(|s| s.name == "information_schema" && s.system));
        assert_eq!(cat.default_schema.as_deref(), Some(db.as_str()));

        let list = |kind, filter: Option<&str>| {
            let req = ListRequest {
                schema: Some(db.clone()),
                kind: Some(kind),
                filter: filter.map(str::to_string),
                limit: None,
            };
            let d = d.clone();
            async move { d.list_objects(&req).await.unwrap() }
        };
        let tables = list(ObjectKind::Table, Some("IT_META")).await;
        let names: Vec<_> = tables.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["sag_it_meta", "sag_it_meta_child"], "{v}");
        assert_eq!(tables[0].detail.as_deref(), Some("InnoDB"));
        assert_eq!(tables[0].comment.as_deref(), Some("meta table"));
        assert!(list(ObjectKind::Table, Some("it!meta")).await.is_empty(), "wildcards are literal");
        let views = list(ObjectKind::View, Some("sag_it_meta")).await;
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].comment, None);
        let funcs = list(ObjectKind::Function, Some("sag_it_meta")).await;
        assert!(funcs[0].detail.as_deref().unwrap().starts_with("returns int"), "{v}");
        let procs = list(ObjectKind::Procedure, Some("sag_it_meta")).await;
        assert_eq!(procs[0].name, "sag_it_meta_p");
        let trigs = list(ObjectKind::Trigger, Some("sag_it_meta")).await;
        assert_eq!(trigs[0].table.as_deref(), Some("sag_it_meta"));
        assert_eq!(trigs[0].detail.as_deref(), Some("BEFORE INSERT"));
        let events = list(ObjectKind::Other, Some("sag_it_meta")).await;
        assert_eq!(events[0].name, "sag_it_meta_e");
        assert!(events[0].detail.as_deref().unwrap().starts_with("event"));

        let t0 = Instant::now();
        let td = d.table_details(&TableRef::new(Some(db.as_str()), "sag_it_meta")).await.unwrap();
        let details_time = t0.elapsed();
        assert_eq!(td.kind, Some(ObjectKind::Table));
        assert_eq!(td.primary_key, ["id", "code"], "{v}");
        let id = td.column("id").unwrap();
        assert_eq!(id.pk, Some(1));
        assert_eq!(id.extra.as_deref(), Some("auto_increment"));
        assert_eq!(id.kind, ValueKind::Int);
        let code = td.column("code").unwrap();
        assert_eq!(code.pk, Some(2));
        assert!(!code.nullable);
        assert_eq!(code.data_type, "varchar(20)");
        assert!(code.default.as_deref().unwrap().contains('x'), "{v}: {:?}", code.default);
        let total = td.column("total").unwrap();
        assert!(total.read_only, "{v}: {total:?}");
        assert!(!td.column("created").unwrap().read_only, "{v}: DEFAULT_GENERATED is writable");
        assert_eq!(td.column("created").unwrap().kind, ValueKind::Timestamp);
        assert_eq!(td.indexes[0].name, "PRIMARY");
        assert!(td.indexes[0].primary && td.indexes[0].unique);
        let ix = td.indexes.iter().find(|i| i.name == "ix_prefix").unwrap();
        assert_eq!(ix.columns, ["code(5)", "id"]);
        assert!(!ix.unique);
        assert!(td.indexes.iter().find(|i| i.name == "uq_code").unwrap().unique);
        assert_eq!(td.triggers.len(), 1);
        assert_eq!(td.triggers[0].timing.as_deref(), Some("BEFORE INSERT"));
        assert!(td.triggers[0].definition.as_deref().unwrap().contains("UPPER"));
        assert!(td.ddl.as_deref().unwrap().starts_with("CREATE TABLE `sag_it_meta`"), "{v}");
        assert_eq!(td.comment.as_deref(), Some("meta table"));
        assert!(td.extra.iter().any(|(k, v)| k == "Engine" && v == "InnoDB"), "{:?}", td.extra);

        let child = d.table_details(&TableRef::new(Some(db.as_str()), "sag_it_meta_child")).await.unwrap();
        assert_eq!(child.foreign_keys.len(), 1);
        let fk = &child.foreign_keys[0];
        assert_eq!(fk.name, "fk_meta");
        assert_eq!(fk.columns, ["mid", "mcode"]);
        assert_eq!(fk.ref_columns, ["id", "code"]);
        assert_eq!(fk.ref_table, TableRef::new(Some(db.as_str()), "sag_it_meta"));
        assert_eq!(fk.on_delete.as_deref(), Some("CASCADE"));

        let view = d.table_details(&TableRef::new(None, "sag_it_meta_v")).await.unwrap();
        assert_eq!(view.kind, Some(ObjectKind::View));
        assert_eq!(view.columns.len(), 2);
        assert!(view.ddl.as_deref().unwrap().contains("VIEW"), "{v}");
        assert!(d.table_details(&TableRef::new(Some(db.as_str()), "sag_it_nope")).await.is_err());

        let def = |kind, name: &str| {
            let obj = ObjectRef { kind: Some(kind), schema: Some(db.clone()), name: name.into(), ..Default::default() };
            let d = d.clone();
            async move { d.definition(&obj).await.unwrap().unwrap_or_default() }
        };
        assert!(def(ObjectKind::View, "sag_it_meta_v").await.contains("CREATE"));
        assert!(def(ObjectKind::Function, "sag_it_meta_f").await.contains("RETURN x + 1"));
        assert!(def(ObjectKind::Procedure, "sag_it_meta_p").await.contains("PROCEDURE"));
        assert!(def(ObjectKind::Trigger, "sag_it_meta_t").await.contains("UPPER"));
        assert!(def(ObjectKind::Other, "sag_it_meta_e").await.contains("EVENT"));
        assert!(def(ObjectKind::Table, "sag_it_meta").await.contains("CREATE TABLE"));
        if mariadb {
            exec(&d, "CREATE SEQUENCE IF NOT EXISTS sag_it_meta_seq").await;
            let seqs = list(ObjectKind::Sequence, Some("sag_it_meta")).await;
            assert_eq!(seqs.len(), 1);
            assert!(def(ObjectKind::Sequence, "sag_it_meta_seq").await.contains("SEQUENCE"));
            exec(&d, "DROP SEQUENCE sag_it_meta_seq").await;
        }
        println!("{v}: catalog in {catalog_time:?}, table details in {details_time:?}");
        for sql in [
            "DROP VIEW sag_it_meta_v",
            "DROP TABLE sag_it_meta_child",
            "DROP TABLE sag_it_meta",
            "DROP FUNCTION sag_it_meta_f",
            "DROP PROCEDURE sag_it_meta_p",
            "DROP EVENT sag_it_meta_e",
        ] {
            exec(&d, sql).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_works_while_a_query_streams() {
    for d in drivers().await {
        let v = label(&d);
        numbers(&d).await;
        let run = Arc::new(Run::default());
        let sql = "SELECT a.n, b.n, SLEEP(0.001) FROM sag_it_k a, sag_it_k b";
        let ctx = ExecContext::new(run.clone(), sql);
        let d2 = d.clone();
        let task = tokio::spawn(async move { d2.execute(sql, &ctx).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let t0 = Instant::now();
        let cat = d.catalog().await.unwrap();
        assert!(!cat.schemas.is_empty());
        let td = d.table_details(&TableRef::new(None, "sag_it_k")).await.unwrap();
        assert_eq!(td.primary_key, ["n"]);
        assert!(t0.elapsed() < Duration::from_secs(2), "{v}: {:?}", t0.elapsed());
        assert!(!task.is_finished());
        run.cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(5), task).await.expect("stops").unwrap();
        res.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn apply_saves_edits_atomically() {
    for d in drivers().await {
        let db = database(&d);
        let v = label(&d);
        exec(&d, "DROP TABLE IF EXISTS sag_it_apply").await;
        exec(&d, "CREATE TABLE sag_it_apply (id INT PRIMARY KEY, name VARCHAR(50), note TEXT)").await;
        exec(&d, "INSERT INTO sag_it_apply VALUES (1, 'one', NULL), (2, 'two', NULL), (3, 'three', NULL)").await;
        let t = TableRef::new(Some(db.as_str()), "sag_it_apply");
        let key = |id: i64| vec![("id".to_string(), Value::Int(id))];
        let changes = vec![
            Change::Update {
                table: t.clone(),
                key: key(1),
                values: vec![("name".into(), Value::Text("C:\\path\\'quoted'".into()))],
            },
            // Unchanged value: still exactly one row matched.
            Change::Update { table: t.clone(), key: key(2), values: vec![("name".into(), Value::Text("two".into()))] },
            Change::Delete { table: t.clone(), key: key(3) },
            Change::Insert {
                table: t.clone(),
                values: vec![("id".into(), Value::Int(4)), ("name".into(), Value::Text("four".into()))],
            },
        ];
        assert_eq!(d.apply(&changes).await.unwrap(), 4, "{v}");
        let got = query_values(d.as_ref(), "SELECT id, name FROM sag_it_apply ORDER BY id").await.unwrap();
        assert_eq!(
            got,
            vec![
                vec![Value::Int(1), Value::Text("C:\\path\\'quoted'".into())],
                vec![Value::Int(2), Value::Text("two".into())],
                vec![Value::Int(4), Value::Text("four".into())],
            ],
            "{v}"
        );
        assert!(!d.in_transaction());

        // A change that finds no row rolls everything back.
        let bad = vec![
            Change::Update {
                table: t.clone(),
                key: key(1),
                values: vec![("name".into(), Value::Text("changed".into()))],
            },
            Change::Delete { table: t.clone(), key: key(99) },
        ];
        let e = d.apply(&bad).await.unwrap_err();
        assert!(format!("{e:#}").contains("0 rows"), "{v}: {e:#}");
        let got = query_values(d.as_ref(), "SELECT name FROM sag_it_apply WHERE id = 1").await.unwrap();
        assert_eq!(got, vec![vec![Value::Text("C:\\path\\'quoted'".into())]]);

        // Under NO_BACKSLASH_ESCAPES, backslashes still round-trip.
        exec(&d, "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',NO_BACKSLASH_ESCAPES')").await;
        let c = vec![Change::Update {
            table: t.clone(),
            key: key(2),
            values: vec![("note".into(), Value::Text("a\\b".into()))],
        }];
        d.apply(&c).await.unwrap();
        let got = query_values(
            d.as_ref(),
            "SELECT note, INSTR(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES') > 0 FROM sag_it_apply WHERE id = 2",
        )
        .await
        .unwrap();
        assert_eq!(got, vec![vec![Value::Text("a\\b".into()), Value::Int(1)]], "{v}: mode restored");
        exec(&d, "SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')").await;

        // Inside the user's transaction: a savepoint, nothing committed.
        exec(&d, "BEGIN").await;
        assert!(d.in_transaction(), "{v}");
        let c = vec![Change::Delete { table: t.clone(), key: key(4) }];
        d.apply(&c).await.unwrap();
        assert!(d.in_transaction(), "{v}: still in the user's transaction");
        exec(&d, "ROLLBACK").await;
        assert!(!d.in_transaction());
        let got = query_values(d.as_ref(), "SELECT COUNT(*) FROM sag_it_apply WHERE id = 4").await.unwrap();
        assert_eq!(got, vec![vec![Value::Int(1)]], "{v}: the rollback undid the applied delete");
        exec(&d, "DROP TABLE sag_it_apply").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only() {
    for (mut c, t) in configs() {
        let rw = sag_mysql::connect(&c, &t).await.unwrap();
        exec(&rw, "CREATE TABLE IF NOT EXISTS sag_it_ro (id INT PRIMARY KEY)").await;
        // Per statement.
        let run = Arc::new(Run::default());
        let mut ctx = ExecContext::new(run.clone(), "INSERT INTO sag_it_ro VALUES (1)");
        ctx.read_only = true;
        let e = rw.execute("INSERT INTO sag_it_ro VALUES (1)", &ctx).await.unwrap_err();
        let db = e.downcast_ref::<DbError>().expect("DbError");
        assert!(db.code.as_deref().unwrap().starts_with("1792"), "{db:?}");
        // ...and the session is writable again afterwards.
        exec(&rw, "INSERT IGNORE INTO sag_it_ro VALUES (2)").await;

        // The whole connection.
        c.read_only = true;
        let ro = sag_mysql::connect(&c, &t).await.unwrap();
        assert!(ro.info().read_only);
        let (_, res) = run_ctx(&ro, "INSERT INTO sag_it_ro VALUES (3)", None).await;
        let e = res.unwrap_err();
        assert!(e.downcast_ref::<DbError>().unwrap().code.as_deref().unwrap().starts_with("1792"));
        let out = query_values(ro.as_ref(), "SELECT COUNT(*) FROM sag_it_ro").await.unwrap();
        assert_eq!(out.len(), 1);
        exec(&rw, "DROP TABLE sag_it_ro").await;
    }
}

/// Streams `SAG_TEST_ROWS` rows (default 2,000,000) and prints rows per second.
#[tokio::test(flavor = "multi_thread")]
async fn throughput() {
    let n: u64 = std::env::var("SAG_TEST_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(2_000_000);
    for d in drivers().await {
        let v = label(&d);
        numbers(&d).await;
        let from = "FROM sag_it_k a, sag_it_k b, sag_it_k c";
        for (label, cols) in [
            ("2 columns", "a.n * 1000000 + b.n * 1000 + c.n AS id, CONCAT('name-', c.n) AS name"),
            (
                "6 columns",
                "a.n * 1000000 + b.n * 1000 + c.n AS id, CONCAT('name-', c.n) AS name, c.n * 1.5e0 AS score, \
                 CAST(c.n / 7 AS DECIMAL(12,4)) AS amount, b.n * 1000000000000 AS big, \
                 TIMESTAMP '2024-01-01 00:00:00' + INTERVAL c.n SECOND AS ts",
            ),
        ] {
            let sql = format!("SELECT {cols} {from} LIMIT {n}");
            let t0 = Instant::now();
            let (r, res) = run_ctx(&d, &sql, None).await;
            res.unwrap();
            let elapsed = t0.elapsed();
            let rs = &rows(&r)[0];
            assert_eq!(rs.row_count(), n);
            let st = rs.status();
            println!(
                "{v} {label}: {} rows in {elapsed:?} = {:.0} rows/s, {} in memory, first rows after {:?}",
                rs.row_count(),
                n as f64 / elapsed.as_secs_f64(),
                sag_core::format::bytes(rs.memory_bytes()),
                st.first_rows.unwrap_or_default(),
            );
        }
    }
}

/// TLS modes against MySQL's auto-generated certificates. Set `SAG_TEST_MYSQL_CA_DIR` to a directory with the
/// server's `ca.pem`, `client-cert.pem` and `client-key.pem` (copied from its data directory).
#[tokio::test(flavor = "multi_thread")]
async fn tls_modes() {
    use sag_core::SslMode;
    let (Some((base, t)), Ok(dir)) =
        (config("SAG_TEST_MYSQL_URL", DbKind::MySql), std::env::var("SAG_TEST_MYSQL_CA_DIR"))
    else {
        return;
    };
    let ca = format!("{dir}/ca.pem");
    let tls_of = |d: &Arc<dyn Driver>| d.info().details.iter().find(|(k, _)| k == "TLS").unwrap().1.clone();
    let with = |mode, ca: &str| {
        let mut c = base.clone();
        c.tls.mode = mode;
        c.tls.ca_cert = ca.to_string();
        c
    };

    let d = sag_mysql::connect(&with(SslMode::Disable, ""), &t).await.unwrap();
    assert_eq!(tls_of(&d), "off");
    let d = sag_mysql::connect(&with(SslMode::Require, ""), &t).await.unwrap();
    assert!(tls_of(&d).starts_with("TLS"), "{}", tls_of(&d));
    let d = sag_mysql::connect(&with(SslMode::VerifyCa, &ca), &t).await.unwrap();
    assert!(tls_of(&d).starts_with("TLS"));
    // The server certificate names no host: full verification must refuse it.
    let e = sag_mysql::connect(&with(SslMode::VerifyFull, &ca), &t).await.err().expect("refused");
    println!("verify-full: {e:#}");
    // Not signed by a system root.
    let e = sag_mysql::connect(&with(SslMode::VerifyCa, ""), &t).await.err().expect("refused");
    println!("verify-ca without the CA: {e:#}");

    // Client certificates: a user that requires one.
    exec(&d, "CREATE USER IF NOT EXISTS 'sag_x509'@'%' IDENTIFIED BY 'x509pw' REQUIRE X509").await;
    exec(&d, &format!("GRANT SELECT ON `{}`.* TO 'sag_x509'@'%'", base.database)).await;
    let mut c = with(SslMode::VerifyCa, &ca);
    c.user = "sag_x509".into();
    c.secrets.password = Some("x509pw".into());
    let e = sag_mysql::connect(&c, &t).await.err().expect("needs a client certificate");
    println!("without a client certificate: {e:#}");
    c.tls.client_cert = format!("{dir}/client-cert.pem");
    c.tls.client_key = format!("{dir}/client-key.pem");
    let x = sag_mysql::connect(&c, &t).await.unwrap();
    assert_eq!(query_values(x.as_ref(), "SELECT 1").await.unwrap(), vec![vec![Value::Int(1)]]);
    exec(&d, "DROP USER 'sag_x509'@'%'").await;
}
