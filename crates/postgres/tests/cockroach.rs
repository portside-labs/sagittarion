//! Tests against a running CockroachDB, through the PostgreSQL driver. Set
//! `SAG_TEST_CRDB=postgres://user[:pass]@host:port/db` to run them, e.g.
//!
//! ```sh
//! docker run -d --name sag-test-crdb -p 26257:26257 cockroachdb/cockroach:latest-v26.4 start-single-node --insecure
//! SAG_TEST_CRDB=postgres://root@127.0.0.1:26257/defaultdb cargo test -p sag-postgres --test cockroach
//! ```

use std::sync::Arc;

use sag_core::*;

fn config(kind: DbKind) -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_CRDB").ok()?;
    let rest = url.strip_prefix("postgres://").or_else(|| url.strip_prefix("postgresql://"))?;
    let (auth, hostdb) = rest.split_once('@')?;
    let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = hostdb.split_once('/').unwrap_or((hostdb, ""));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "26257"));
    let mut c = ConnectionConfig::new(kind);
    c.host = host.into();
    c.port = port.parse().ok()?;
    c.user = user.into();
    c.database = db.into();
    if !pass.is_empty() {
        c.secrets.password = Some(pass.into());
    }
    c.tls.mode = SslMode::Prefer;
    Some(c)
}

async fn driver(kind: DbKind) -> Option<Arc<dyn Driver>> {
    let c = config(kind)?;
    Some(sag_postgres::connect(&c, &NetTarget::direct(&c)).await.expect("connect"))
}

async fn run(d: &Arc<dyn Driver>, sql: &str) -> Vec<Outcome> {
    let run = Arc::new(Run::new(None));
    let stmts: Vec<String> =
        sag_core::split::split(sql, Dialect::Postgres).iter().map(|s| s.text(sql).to_string()).collect();
    run_statements(d.clone(), stmts, run.clone(), None, false).await;
    run.outcomes()
}

fn no_errors(out: &[Outcome]) {
    assert!(out.iter().all(|o| !matches!(o, Outcome::Error { .. })), "{out:?}");
}

fn rows(o: &Outcome) -> &Arc<ResultSet> {
    match o {
        Outcome::Rows(r) => r,
        other => panic!("expected rows, got {other:?}"),
    }
}

macro_rules! need {
    ($kind:expr) => {
        match driver($kind).await {
            Some(d) => d,
            None => {
                eprintln!("SAG_TEST_CRDB not set; skipping");
                return;
            }
        }
    };
}

async fn list(d: &Arc<dyn Driver>, schema: &str, kind: ObjectKind) -> Vec<ObjectSummary> {
    d.list_objects(&ListRequest { schema: Some(schema.into()), kind: Some(kind), ..Default::default() })
        .await
        .unwrap_or_else(|e| panic!("listing {kind:?}: {e:#}"))
}

fn names(objects: &[ObjectSummary]) -> Vec<&str> {
    objects.iter().map(|o| o.name.as_str()).collect()
}

/// Connected as PostgreSQL (CockroachDB speaks its protocol): the sidebar still lists tables, which it
/// didn't while the catalog filtered on `relispartition` (always NULL in CockroachDB).
#[tokio::test]
async fn postgres_connection_lists_tables() {
    let d = need!(DbKind::Postgres);
    assert_eq!(d.kind(), DbKind::Postgres);
    assert!(d.info().version.starts_with("CockroachDB "), "{}", d.info().version);
    no_errors(
        &run(
            &d,
            "DROP SCHEMA IF EXISTS sagpgkind CASCADE;
             CREATE SCHEMA sagpgkind;
             CREATE TABLE sagpgkind.a (id INT PRIMARY KEY);
             CREATE TABLE sagpgkind.b (id INT PRIMARY KEY);",
        )
        .await,
    );
    let cat = d.catalog().await.unwrap();
    let s = cat.schemas.iter().find(|s| s.name == "sagpgkind").expect("schema listed");
    assert_eq!(s.count(ObjectKind::Table), Some(2));
    assert_eq!(names(&list(&d, "sagpgkind", ObjectKind::Table).await), ["a", "b"]);
    run(&d, "DROP SCHEMA sagpgkind CASCADE").await;
}

#[tokio::test]
async fn schema_browse_and_edit() {
    let d = need!(DbKind::CockroachDb);
    assert_eq!(d.kind(), DbKind::CockroachDb);
    let info = d.info();
    assert!(info.version.starts_with("CockroachDB "), "{}", info.version);
    assert!(!d.capabilities().object_kinds.contains(&ObjectKind::ForeignTable));
    no_errors(
        &run(
            &d,
            "DROP SCHEMA IF EXISTS sagcrdb CASCADE;
             DROP SCHEMA IF EXISTS sagcrdb_other CASCADE;
             CREATE SCHEMA sagcrdb;
             CREATE SCHEMA sagcrdb_other;
             CREATE TYPE sagcrdb.mood AS ENUM ('sad', 'ok', 'happy');
             CREATE TABLE sagcrdb.people (id INT PRIMARY KEY, name STRING NOT NULL, age INT, m sagcrdb.mood,
               note STRING DEFAULT 'x', INDEX people_name (name));
             COMMENT ON TABLE sagcrdb.people IS 'humans';
             CREATE TABLE sagcrdb.notes (body STRING, n INT);
             CREATE TABLE sagcrdb.sharded (id INT PRIMARY KEY USING HASH, v STRING);
             CREATE SEQUENCE sagcrdb.counter START 10;
             CREATE VIEW sagcrdb.adults AS SELECT id, name FROM sagcrdb.people WHERE age >= 18;
             CREATE VIEW sagcrdb_other.adults AS SELECT 1 AS one;
             CREATE MATERIALIZED VIEW sagcrdb.kids AS SELECT id, name FROM sagcrdb.people WHERE age < 18;
             CREATE FUNCTION sagcrdb.add(a INT, b INT) RETURNS INT LANGUAGE SQL AS 'SELECT a + b';
             CREATE PROCEDURE sagcrdb.bump() LANGUAGE PLpgSQL AS $$ BEGIN UPDATE sagcrdb.people SET age = age + 1; END $$;
             CREATE FUNCTION sagcrdb.touch() RETURNS TRIGGER LANGUAGE PLpgSQL AS $$ BEGIN RETURN NEW; END $$;
             CREATE TRIGGER people_touch BEFORE UPDATE ON sagcrdb.people FOR EACH ROW EXECUTE FUNCTION sagcrdb.touch();
             INSERT INTO sagcrdb.people (id, name, age) VALUES (1, 'ann', 30), (2, 'bob', 12), (3, 'cy', 50);
             INSERT INTO sagcrdb.notes VALUES ('first', 1), ('second', 2);",
        )
        .await,
    );

    // The sidebar: counts per kind, and CockroachDB's own schemas kept with the system ones.
    let cat = d.catalog().await.unwrap();
    let s = cat.schemas.iter().find(|s| s.name == "sagcrdb").expect("schema listed");
    assert!(!s.system);
    assert_eq!(s.count(ObjectKind::Table), Some(3));
    assert_eq!(s.count(ObjectKind::View), Some(1));
    assert_eq!(s.count(ObjectKind::MaterializedView), Some(1));
    assert_eq!(s.count(ObjectKind::Sequence), Some(1));
    assert_eq!(s.count(ObjectKind::Function), Some(2));
    assert_eq!(s.count(ObjectKind::Procedure), Some(1));
    assert_eq!(s.count(ObjectKind::Type), Some(1));
    assert_eq!(s.count(ObjectKind::Trigger), Some(1));
    for system in ["crdb_internal", "pg_extension", "pg_catalog", "information_schema"] {
        assert!(cat.schemas.iter().any(|s| s.name == system && s.system), "{system} is a system schema");
    }

    let tables = list(&d, "sagcrdb", ObjectKind::Table).await;
    assert_eq!(names(&tables), ["notes", "people", "sharded"]);
    assert_eq!(tables[1].comment.as_deref(), Some("humans"));
    assert_eq!(names(&list(&d, "sagcrdb", ObjectKind::View).await), ["adults"]);
    assert_eq!(names(&list(&d, "sagcrdb", ObjectKind::MaterializedView).await), ["kids"]);
    assert_eq!(names(&list(&d, "sagcrdb", ObjectKind::Sequence).await), ["counter"]);
    assert_eq!(names(&list(&d, "sagcrdb", ObjectKind::Procedure).await), ["bump"]);
    let types = list(&d, "sagcrdb", ObjectKind::Type).await;
    assert_eq!((types[0].name.as_str(), types[0].detail.as_deref()), ("mood", Some("enum")));
    let triggers = list(&d, "sagcrdb", ObjectKind::Trigger).await;
    assert_eq!((triggers[0].name.as_str(), triggers[0].table.as_deref()), ("people_touch", Some("people")));
    let funcs = list(&d, "sagcrdb", ObjectKind::Function).await;
    assert_eq!(names(&funcs), ["add", "touch"]);
    let def = d
        .definition(&ObjectRef {
            kind: Some(ObjectKind::Function),
            schema: Some("sagcrdb".into()),
            name: "add".into(),
            table: None,
            detail: funcs[0].detail.clone(),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(def.contains("SELECT a + b"), "{def}");

    // Structure, with CockroachDB's own DDL.
    let people = TableRef::new(Some("sagcrdb"), "people");
    let det = d.table_details(&people).await.unwrap();
    assert_eq!(det.primary_key, ["id"]);
    assert_eq!(det.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name", "age", "m", "note"]);
    assert!(!det.columns[1].nullable);
    assert!(det.indexes.iter().any(|i| i.name == "people_name" && i.columns == ["name"]));
    assert_eq!(det.triggers.len(), 1);
    let ddl = det.ddl.unwrap();
    assert!(ddl.starts_with("CREATE TABLE sagcrdb.people ("), "{ddl}");
    assert!(ddl.contains("COMMENT ON TABLE sagcrdb.people IS 'humans'"), "{ddl}");

    // A view's DDL is its own, not another schema's view of the same name.
    let view = d.table_details(&TableRef::new(Some("sagcrdb"), "adults")).await.unwrap();
    let ddl = view.ddl.unwrap();
    assert!(ddl.starts_with("CREATE VIEW sagcrdb.adults") && ddl.contains("sagcrdb.people"), "{ddl}");
    let seq = d
        .definition(&ObjectRef {
            kind: Some(ObjectKind::Sequence),
            schema: Some("sagcrdb".into()),
            name: "counter".into(),
            table: None,
            detail: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert!(seq.starts_with("CREATE SEQUENCE sagcrdb.counter") && seq.contains("START 10"), "{seq}");

    // Hidden columns: a hash-sharded key is just its visible column; a table without a primary key is
    // keyed by the `rowid` CockroachDB adds, the way SQLite's rowid is.
    let sharded = d.table_details(&TableRef::new(Some("sagcrdb"), "sharded")).await.unwrap();
    assert_eq!(sharded.primary_key, ["id"]);
    assert_eq!(sharded.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    let notes_t = TableRef::new(Some("sagcrdb"), "notes");
    let notes = d.table_details(&notes_t).await.unwrap();
    assert!(notes.primary_key.is_empty());
    assert_eq!(notes.rowid.as_deref(), Some("rowid"));
    assert_eq!(notes.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["body", "n"]);

    // Browse and edit that table by its rowid.
    let r = Arc::new(Run::new(None));
    let ctx = ExecContext::new(r.clone(), "");
    let info = d
        .browse(
            &BrowseRequest {
                table: notes_t.clone(),
                offset: 0,
                limit: Some(100),
                order_by: vec![("n".into(), SortDir::Asc)],
                filter: None,
                key_columns: notes.key_columns(),
                rowid: notes.rowid.clone(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(info.key, [("rowid".to_string(), 0)]);
    let rs = rows(&r.outcomes()[0]).clone();
    assert_eq!(rs.row_count(), 2);
    let snap = rs.snapshot();
    let Cell::Int(first) = snap.cell(0, 0) else { panic!("rowid {:?}", snap.cell(0, 0)) };
    let n = d
        .apply(&[Change::Update {
            table: notes_t.clone(),
            key: vec![("rowid".into(), Value::Int(first))],
            values: vec![("body".into(), "edited".into())],
        }])
        .await
        .unwrap();
    assert_eq!(n, 1);
    let out = run(&d, "SELECT body FROM sagcrdb.notes WHERE n = 1").await;
    assert_eq!(rows(&out[0]).snapshot().cell(0, 0), Cell::Text("edited"));

    // Edits on a table with a key, all or nothing.
    let n = d
        .apply(&[
            Change::Update {
                table: people.clone(),
                key: vec![("id".into(), Value::Int(1))],
                values: vec![("age".into(), Value::Int(31))],
            },
            Change::Insert {
                table: people.clone(),
                values: vec![("id".into(), Value::Int(4)), ("name".into(), "dee".into())],
            },
            Change::Delete { table: people.clone(), key: vec![("id".into(), Value::Int(2))] },
        ])
        .await
        .unwrap();
    assert_eq!(n, 3);
    let bad = d
        .apply(&[
            Change::Update {
                table: people.clone(),
                key: vec![("id".into(), Value::Int(1))],
                values: vec![("age".into(), Value::Int(99))],
            },
            Change::Delete { table: people.clone(), key: vec![("id".into(), Value::Int(999))] },
        ])
        .await;
    assert!(bad.is_err());
    assert_eq!(d.count(&people, None).await.unwrap(), Some(3));
    assert_eq!(d.count(&people, Some("age > 30")).await.unwrap(), Some(2));

    run(&d, "DROP SCHEMA sagcrdb CASCADE; DROP SCHEMA sagcrdb_other CASCADE").await;
}

#[tokio::test]
async fn statements_errors_and_transactions() {
    let d = need!(DbKind::CockroachDb);
    // Several statements in one string (refused as a prepared statement, run as a simple query).
    let out = run(&d, "SELECT 1; SELECT 2").await;
    no_errors(&out);
    let d2 = d.clone();
    let r = Arc::new(Run::new(None));
    run_statements(d2, vec!["SELECT 3; SELECT 4".into()], r.clone(), None, false).await;
    let outs = r.outcomes();
    assert_eq!(rows(outs.last().unwrap()).snapshot().cell(0, 0), Cell::Int(4), "{outs:?}");

    // Syntax errors carry their position (from the caret in CockroachDB's detail), in characters.
    let out = run(&d, "select 'héllo',\n  2 frm x").await;
    match &out[0] {
        Outcome::Error { position, .. } => assert_eq!(*position, Some(25)),
        other => panic!("expected an error, got {other:?}"),
    }

    run(&d, "BEGIN").await;
    assert!(d.in_transaction());
    run(&d, "ROLLBACK").await;
    assert!(!d.in_transaction());
}
