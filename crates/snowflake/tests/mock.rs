//! The driver against a local mock of the SQL REST API v2 (no Snowflake account needed).

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use parking_lot::Mutex;
use sag_core::*;
use serde_json::{Value as J, json};

#[derive(Debug, Clone)]
struct Req {
    query: String,
    auth: String,
    token_type: String,
    body: J,
}

impl Req {
    fn statement(&self) -> &str {
        self.body["statement"].as_str().unwrap_or("")
    }
}

#[derive(Default)]
struct Mock {
    log: Mutex<Vec<Req>>,
    polls: AtomicUsize,
    flaky: AtomicUsize,
    cancelled: Mutex<Vec<String>>,
}

impl Mock {
    fn statements(&self) -> Vec<String> {
        self.log.lock().iter().map(|r| r.statement().to_string()).collect()
    }

    fn last(&self, prefix: &str) -> Req {
        self.log.lock().iter().rev().find(|r| r.statement().starts_with(prefix)).cloned().expect(prefix)
    }
}

fn json_response(status: StatusCode, body: J) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

/// A finished `ResultSet` with columns `(name, type)` and string rows.
fn result(cols: &[(&str, &str)], rows: J) -> Response {
    let n = rows.as_array().map_or(0, Vec::len);
    let row_type: Vec<J> = cols
        .iter()
        .map(|(name, ty)| {
            let mut t = json!({"name": name, "type": ty, "nullable": true});
            match *ty {
                "fixed" => {
                    t["precision"] = json!(38);
                    t["scale"] = json!(0);
                }
                "fixed2" => {
                    t["type"] = json!("fixed");
                    t["precision"] = json!(10);
                    t["scale"] = json!(2);
                }
                "timestamp_ntz" => t["scale"] = json!(3),
                "text" => t["length"] = json!(16777216),
                _ => {}
            }
            t
        })
        .collect();
    json_response(
        StatusCode::OK,
        json!({
            "resultSetMetaData": {"numRows": n, "format": "jsonv2", "partitionInfo": [{"rowCount": n}], "rowType": row_type},
            "data": rows,
            "code": "090001",
            "statementHandle": "h-any",
            "message": "Statement executed successfully."
        }),
    )
}

fn accepted(handle: &str) -> Response {
    json_response(
        StatusCode::ACCEPTED,
        json!({
            "code": "333334",
            "message": "Asynchronous execution in progress.",
            "statementHandle": handle,
            "statementStatusUrl": format!("/api/v2/statements/{handle}")
        }),
    )
}

fn status_row(msg: &str) -> Response {
    result(&[("status", "text")], json!([[msg]]))
}

fn gzip(s: &str) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(s.as_bytes()).unwrap();
    e.finish().unwrap()
}

async fn statements(State(m): State<Arc<Mock>>, RawQuery(q): RawQuery, headers: HeaderMap, body: Bytes) -> Response {
    let body: J = serde_json::from_slice(&body).unwrap_or(J::Null);
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let req = Req {
        query: q.unwrap_or_default(),
        auth: h("authorization"),
        token_type: h("x-snowflake-authorization-token-type"),
        body,
    };
    m.log.lock().push(req.clone());
    let mut sql = req.statement().trim().to_string();
    // A leading line comment (the driver sends statements as written).
    if let Some(rest) = sql.strip_prefix("--") {
        sql = rest.split_once('\n').map_or("", |x| x.1).trim().to_string();
    }
    let s = sql.as_str();
    let str_or_null = |k: &str| req.body.get(k).cloned().unwrap_or(J::Null);

    if s.starts_with("SELECT CURRENT_VERSION()") {
        let db = str_or_null("database");
        let schema = match (req.body.get("schema"), db.is_null()) {
            (Some(s), _) => s.clone(),
            (None, false) => json!("PUBLIC"),
            (None, true) => J::Null,
        };
        let role = req.body.get("role").cloned().unwrap_or(json!("PUBLIC"));
        let cols = ["V", "U", "R", "D", "S", "W"].map(|c| (c, "text"));
        return result(&cols, json!([["9.1.0", "JSMITH", role, db, schema, str_or_null("warehouse")]]));
    }
    if s.starts_with("SELECT TYPES") {
        return result(
            &[
                ("N", "fixed"),
                ("D", "fixed2"),
                ("F", "real"),
                ("B", "boolean"),
                ("DT", "date"),
                ("TS", "timestamp_ntz"),
                ("BIN", "binary"),
                ("V", "variant"),
                ("T", "text"),
            ],
            json!([
                [
                    "42",
                    "3.14",
                    "1.5",
                    "true",
                    "18262",
                    "1616173619.123000000",
                    "DEADBEEF",
                    "{\"a\":1}",
                    "h\u{e9}llo \"q\""
                ],
                [null, null, "-inf", "false", null, null, null, null, null]
            ]),
        );
    }
    if s == "SELECT * FROM BIG" {
        let mut r = json!({
            "resultSetMetaData": {
                "numRows": 6, "format": "jsonv2",
                "partitionInfo": [{"rowCount": 2}, {"rowCount": 2}, {"rowCount": 2}],
                "rowType": [{"name": "I", "type": "fixed", "scale": 0, "precision": 38}]
            },
            "data": [["1"], ["2"]],
            "statementHandle": "h-big"
        });
        r["code"] = json!("090001");
        return json_response(StatusCode::OK, r);
    }
    if s == "SELECT SLOW" {
        return accepted("h-slow");
    }
    if s == "SELECT FOREVER" {
        return accepted("h-forever");
    }
    if s == "SELECT HANG" {
        if req.query.contains("async=true") {
            return accepted("h-hang");
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        return status_row("too late");
    }
    if s == "SELECT FLAKY" {
        if m.flaky.fetch_add(1, Ordering::SeqCst) == 0 {
            return json_response(StatusCode::SERVICE_UNAVAILABLE, json!({"message": "busy"}));
        }
        return result(&[("X", "fixed")], json!([["7"]]));
    }
    if s == "SELECT BAD" {
        return json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({
                "code": "001003", "sqlState": "42000", "statementHandle": "h-bad",
                "message": "SQL compilation error:\nsyntax error line 1 at position 7 unexpected 'BAD'."
            }),
        );
    }
    if s.starts_with("INSERT INTO T") {
        let mut r = json!({
            "resultSetMetaData": {"numRows": 1, "format": "jsonv2", "partitionInfo": [{"rowCount": 1}],
                "rowType": [{"name": "number of rows inserted", "type": "fixed", "scale": 0}]},
            "data": [["1"]],
            "stats": {"numRowsInserted": 1}
        });
        r["statementHandle"] = json!("h-ins");
        return json_response(StatusCode::OK, r);
    }
    if s.starts_with("UPDATE T") {
        return result(
            &[("number of rows updated", "fixed"), ("number of multi-joined rows updated", "fixed")],
            json!([["3", "0"]]),
        );
    }
    if s.starts_with("CREATE TABLE") {
        return status_row("Table X successfully created.");
    }
    if s.to_ascii_uppercase().starts_with("USE ") {
        return status_row("Statement executed successfully.");
    }
    if s.starts_with("EXECUTE IMMEDIATE") {
        let msg = if s.contains("FAILME") { "change 1 affected 0 rows" } else { "ok" };
        return result(&[("anonymous block", "text")], json!([[msg]]));
    }
    // Metadata.
    if s.contains("INFORMATION_SCHEMA.SCHEMATA") {
        return result(
            &[("S", "text"), ("K", "text"), ("N", "fixed")],
            json!([
                ["PUBLIC", "schema", "0"],
                ["PUBLIC", "table", "2"],
                ["PUBLIC", "view", "1"],
                ["PUBLIC", "function", "1"],
                ["INFORMATION_SCHEMA", "schema", "0"],
                ["INFORMATION_SCHEMA", "view", "30"],
                ["STAGING", "schema", "0"]
            ]),
        );
    }
    if s == "SHOW SCHEMAS IN ACCOUNT" {
        return result(
            &[("created_on", "text"), ("name", "text"), ("database_name", "text")],
            json!([["x", "PUBLIC", "SALES"], ["x", "INFORMATION_SCHEMA", "SALES"], ["x", "RAW", "my.db"]]),
        );
    }
    let table_cols = [
        ("created_on", "text"),
        ("name", "text"),
        ("database_name", "text"),
        ("schema_name", "text"),
        ("kind", "text"),
        ("comment", "text"),
        ("rows", "fixed"),
        ("bytes", "fixed"),
        ("owner", "text"),
    ];
    if s == "SHOW TABLES IN SCHEMA \"SALES\".\"PUBLIC\"" {
        return result(
            &table_cols,
            json!([
                ["x", "ORDERS", "SALES", "PUBLIC", "TABLE", "Orders", "42", "1024", "SYSADMIN"],
                ["x", "tmp_x", "SALES", "PUBLIC", "TRANSIENT", null, "0", "0", "SYSADMIN"]
            ]),
        );
    }
    if s.starts_with("SHOW TABLES LIKE 'ORDERS' IN SCHEMA \"SALES\".\"PUBLIC\"") {
        return result(
            &table_cols,
            json!([
                ["x", "orders", "SALES", "PUBLIC", "TABLE", "decoy", "1", "1", "SYSADMIN"],
                ["x", "ORDERS", "SALES", "PUBLIC", "TABLE", "Orders", "42", "1024", "SYSADMIN"]
            ]),
        );
    }
    if s.starts_with("SHOW VIEWS LIKE") {
        return result(&[("name", "text"), ("is_materialized", "text"), ("text", "text")], json!([]));
    }
    if s.starts_with("SHOW USER FUNCTIONS IN SCHEMA") {
        return result(
            &[("name", "text"), ("arguments", "text"), ("is_builtin", "text"), ("description", "text")],
            json!([["ADD1", "ADD1(N NUMBER) RETURN NUMBER", "N", "adds one"]]),
        );
    }
    let key_cols = [("constraint_name", "text"), ("column_name", "text"), ("key_sequence", "fixed")];
    if s.starts_with("SHOW PRIMARY KEYS IN TABLE \"SALES\".\"PUBLIC\".\"ORDERS\"") {
        return result(&key_cols, json!([["PK_ORDERS", "ID", "1"]]));
    }
    if s.starts_with("SHOW UNIQUE KEYS") {
        return result(&key_cols, json!([]));
    }
    if s.starts_with("SHOW IMPORTED KEYS") {
        return result(
            &[
                ("pk_database_name", "text"),
                ("pk_schema_name", "text"),
                ("pk_table_name", "text"),
                ("pk_column_name", "text"),
                ("fk_column_name", "text"),
                ("key_sequence", "fixed"),
                ("update_rule", "text"),
                ("delete_rule", "text"),
                ("fk_name", "text"),
            ],
            json!([["SALES", "PUBLIC", "CUSTOMERS", "ID", "CUSTOMER_ID", "1", "NO ACTION", "CASCADE", "FK_CUST"]]),
        );
    }
    if s.contains("INFORMATION_SCHEMA.COLUMNS") {
        let cols = [
            "COLUMN_NAME",
            "DATA_TYPE",
            "IS_NULLABLE",
            "COLUMN_DEFAULT",
            "CHARACTER_MAXIMUM_LENGTH",
            "NUMERIC_PRECISION",
            "NUMERIC_SCALE",
            "DATETIME_PRECISION",
            "IS_IDENTITY",
            "IDENTITY_START",
            "IDENTITY_INCREMENT",
            "COMMENT",
        ]
        .map(|c| (c, "text"));
        return result(
            &cols,
            json!([
                ["ID", "NUMBER", "NO", null, null, "38", "0", null, "YES", "1", "1", null],
                ["CUSTOMER_ID", "NUMBER", "YES", null, null, "38", "0", null, "NO", null, null, null],
                ["NOTE", "TEXT", "YES", null, "100", null, null, null, "NO", null, null, "free text"],
                ["AT", "TIMESTAMP_NTZ", "YES", null, null, null, null, "9", "NO", null, null, null]
            ]),
        );
    }
    if s.starts_with("SELECT GET_DDL(") {
        return result(&[("DDL", "text")], json!([["create or replace TABLE ORDERS (ID NUMBER(38,0));"]]));
    }
    if s.starts_with("SELECT COUNT(*) FROM") {
        return result(&[("COUNT(*)", "fixed")], json!([["42"]]));
    }
    if s.starts_with("SELECT * FROM") {
        return result(&[("ID", "fixed"), ("NOTE", "text")], json!([["1", "a"], ["2", "b"]]));
    }
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"code": "002003", "sqlState": "02000", "message": format!("mock: unknown statement {s}")}),
    )
}

async fn statement_status(State(m): State<Arc<Mock>>, Path(handle): Path<String>, RawQuery(q): RawQuery) -> Response {
    let q = q.unwrap_or_default();
    if let Some(p) = q.strip_prefix("partition=") {
        assert_eq!(handle, "h-big");
        return match p {
            "1" => (
                [(header::CONTENT_ENCODING, "gzip"), (header::CONTENT_TYPE, "application/json")],
                gzip(r#"{"data":[["3"],["4"]]}"#),
            )
                .into_response(),
            // Compressed without saying so: the driver checks the magic bytes.
            "2" => ([(header::CONTENT_TYPE, "application/octet-stream")], gzip(r#"[["5"],["6"]]"#)).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        };
    }
    match handle.as_str() {
        "h-slow" => {
            if m.polls.fetch_add(1, Ordering::SeqCst) < 2 {
                accepted("h-slow")
            } else {
                result(&[("R", "text")], json!([["done"]]))
            }
        }
        "h-forever" => accepted("h-forever"),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn cancel(State(m): State<Arc<Mock>>, Path(handle): Path<String>) -> Response {
    m.cancelled.lock().push(handle);
    json_response(StatusCode::OK, json!({"code": "000604", "message": "Statement cancelled."}))
}

async fn start() -> (Arc<Mock>, String) {
    let m = Arc::new(Mock::default());
    let app = Router::new()
        .route("/api/v2/statements", post(statements))
        .route("/api/v2/statements/{handle}", get(statement_status))
        .route("/api/v2/statements/{handle}/cancel", post(cancel))
        .with_state(m.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (m, format!("http://{addr}"))
}

fn config(url: &str) -> ConnectionConfig {
    let mut c = ConnectionConfig::new(DbKind::Snowflake);
    c.url = url.into();
    c.user = "jsmith".into();
    c.database = "SALES".into();
    c.set_option(opt::ACCOUNT, "xy12345");
    c.set_option(opt::WAREHOUSE, "wh");
    c.secrets.token = Some("pat-secret".into());
    c
}

async fn connect(m_url: &str) -> Arc<dyn Driver> {
    sag_snowflake::connect(&config(m_url)).await.expect("connect")
}

/// Runs one statement and returns its outcomes.
async fn exec(d: &Arc<dyn Driver>, sql: &str, max_rows: Option<u64>) -> anyhow::Result<Vec<Outcome>> {
    let run = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run.clone(), sql);
    ctx.max_rows = max_rows;
    d.execute(sql, &ctx).await?;
    Ok(run.outcomes())
}

fn rows_of(o: &Outcome) -> (Arc<ResultSet>, Vec<Vec<Value>>) {
    let Outcome::Rows(rs) = o else { panic!("expected rows, got {o:?}") };
    let snap = rs.snapshot();
    let rows = (0..snap.rows).map(|i| snap.row_values(i)).collect();
    (rs.clone(), rows)
}

async fn eventually(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connects_with_a_token_and_reads_the_session() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let first = m.log.lock()[0].clone();
    assert!(first.statement().starts_with("SELECT CURRENT_VERSION(), CURRENT_USER()"));
    assert_eq!(first.auth, "Bearer pat-secret");
    assert_eq!(first.token_type, "PROGRAMMATIC_ACCESS_TOKEN");
    assert!(first.query.starts_with("requestId="), "{}", first.query);
    assert!(!first.query.contains("retry"));
    assert_eq!(first.body["database"], "SALES");
    assert_eq!(first.body["warehouse"], "WH");
    assert_eq!(first.body["parameters"]["MULTI_STATEMENT_COUNT"], "1");
    assert_eq!(first.body["parameters"]["BINARY_OUTPUT_FORMAT"], "HEX");

    assert_eq!(d.kind(), DbKind::Snowflake);
    let info = d.info();
    assert_eq!(info.version, "Snowflake 9.1.0");
    assert_eq!(info.label, "JSMITH@xy12345");
    assert_eq!(info.database.as_deref(), Some("SALES"));
    let detail = |k: &str| info.details.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(detail("Schema").as_deref(), Some("PUBLIC"));
    assert_eq!(detail("Role").as_deref(), Some("PUBLIC"));
    assert_eq!(detail("Authentication").as_deref(), Some("Programmatic access token"));
    let caps = d.capabilities();
    assert!(!caps.transactions && caps.edit);
    assert_eq!(caps.dialect, Dialect::Snowflake);

    // Later statements carry the resolved schema.
    exec(&d, "SELECT 1", None).await.ok();
    assert_eq!(m.last("SELECT 1").body["schema"], "PUBLIC");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_pair_authentication_signs_a_jwt() {
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    let (m, url) = start().await;
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let path = std::env::temp_dir().join(format!("sag-sf-test-{}.p8", uuid::Uuid::new_v4()));
    std::fs::write(&path, key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
    let mut c = config(&url);
    c.secrets.token = None;
    c.set_option(opt::AUTH, "keypair");
    c.set_option(opt::PRIVATE_KEY_PATH, path.to_str().unwrap());
    let d = sag_snowflake::connect(&c).await;
    std::fs::remove_file(&path).ok();
    let d = d.expect("connect with a key pair");
    let first = m.log.lock()[0].clone();
    assert_eq!(first.token_type, "KEYPAIR_JWT");
    let jwt = first.auth.strip_prefix("Bearer ").unwrap();
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3);
    let claims: J =
        serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    assert!(claims["iss"].as_str().unwrap().starts_with("XY12345.JSMITH.SHA256:"));
    assert_eq!(claims["sub"], "XY12345.JSMITH");
    let (iat, exp) = (claims["iat"].as_u64().unwrap(), claims["exp"].as_u64().unwrap());
    assert_eq!(exp - iat, 59 * 60);
    let info = d.info();
    assert!(info.details.iter().any(|(k, v)| k == "Authentication" && v.starts_with("Key pair (SHA256:")));

    // Missing pieces are reported before any request.
    let mut c2 = config(&url);
    c2.set_option(opt::AUTH, "keypair");
    let err = sag_snowflake::connect(&c2).await.err().unwrap();
    assert!(format!("{err:#}").contains("private key"), "{err:#}");
    let mut c3 = config(&url);
    c3.secrets.token = None;
    let err = sag_snowflake::connect(&c3).await.err().unwrap();
    assert!(format!("{err:#}").contains("token"), "{err:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn converts_every_type() {
    let (_m, url) = start().await;
    let d = connect(&url).await;
    let out = exec(&d, "SELECT TYPES", None).await.unwrap();
    let (rs, rows) = rows_of(&out[0]);
    let kinds: Vec<ValueKind> = rs.columns.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [
            ValueKind::Int,
            ValueKind::Decimal,
            ValueKind::Float,
            ValueKind::Bool,
            ValueKind::Date,
            ValueKind::Timestamp,
            ValueKind::Binary,
            ValueKind::Json,
            ValueKind::Text
        ]
    );
    assert_eq!(rs.columns[1].type_name, "NUMBER(10,2)");
    let r = &rows[0];
    assert_eq!(r[0], Value::Int(42));
    assert_eq!(r[1].to_plain(), "3.14");
    assert_eq!(r[2], Value::Float(1.5));
    assert_eq!(r[3], Value::Bool(true));
    assert_eq!(r[4].to_plain(), "2020-01-01");
    assert_eq!(r[5].to_plain(), "2021-03-19 17:06:59.123");
    assert_eq!(r[6], Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]));
    assert_eq!(r[7].to_plain(), "{\"a\":1}");
    assert_eq!(r[8].to_plain(), "h\u{e9}llo \"q\"");
    let r = &rows[1];
    assert!(r[0].is_null() && r[1].is_null() && r[4].is_null() && r[8].is_null());
    assert_eq!(r[2], Value::Float(f64::NEG_INFINITY));
    assert_eq!(r[3], Value::Bool(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_partitions_in_order() {
    let (_m, url) = start().await;
    let d = connect(&url).await;
    let out = exec(&d, "SELECT * FROM BIG", None).await.unwrap();
    let (rs, rows) = rows_of(&out[0]);
    let ids: Vec<Value> = rows.into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, (1..=6).map(Value::Int).collect::<Vec<_>>());
    assert!(rs.is_finished() && !rs.status().truncated);

    // A row limit stops reading and marks the result truncated.
    let out = exec(&d, "SELECT * FROM BIG", Some(3)).await.unwrap();
    let (rs, rows) = rows_of(&out[0]);
    assert_eq!(rows.len(), 3);
    assert!(rs.status().truncated);
    let out = exec(&d, "SELECT * FROM BIG", Some(6)).await.unwrap();
    let (rs, rows) = rows_of(&out[0]);
    assert_eq!(rows.len(), 6);
    assert!(!rs.status().truncated, "every row was read");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polls_asynchronous_statements() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let out = exec(&d, "SELECT SLOW", None).await.unwrap();
    let (_, rows) = rows_of(&out[0]);
    assert_eq!(rows[0][0].to_plain(), "done");
    assert_eq!(m.polls.load(Ordering::SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_carry_code_and_position() {
    let (_m, url) = start().await;
    let d = connect(&url).await;
    let err = exec(&d, "SELECT BAD", None).await.err().unwrap();
    let db = err.downcast_ref::<DbError>().expect("a DbError");
    assert_eq!(db.code.as_deref(), Some("001003"));
    assert_eq!(db.position, Some(8));
    assert!(db.message.contains("syntax error"));
    assert!(db.detail.as_deref().unwrap_or("").contains("42000"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_unavailable_with_the_same_request_id() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let out = exec(&d, "SELECT FLAKY", None).await.unwrap();
    assert_eq!(rows_of(&out[0]).1[0][0], Value::Int(7));
    let tries: Vec<Req> = m.log.lock().iter().filter(|r| r.statement() == "SELECT FLAKY").cloned().collect();
    assert_eq!(tries.len(), 2);
    let id = |r: &Req| r.query.split('&').next().unwrap().to_string();
    assert_eq!(id(&tries[0]), id(&tries[1]));
    assert!(!tries[0].query.contains("retry=true"));
    assert!(tries[1].query.contains("retry=true"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dml_and_ddl_report_counts_and_messages() {
    let (_m, url) = start().await;
    let d = connect(&url).await;
    let done = |o: &Outcome| match o {
        Outcome::Done { affected, message, .. } => (*affected, message.clone()),
        other => panic!("expected done, got {other:?}"),
    };
    assert_eq!(done(&exec(&d, "INSERT INTO T VALUES (1)", None).await.unwrap()[0]), (Some(1), None));
    assert_eq!(done(&exec(&d, "UPDATE T SET A = 1", None).await.unwrap()[0]), (Some(3), None));
    assert_eq!(
        done(&exec(&d, "CREATE TABLE X (A INT)", None).await.unwrap()[0]),
        (None, Some("Table X successfully created.".into()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn use_changes_the_context_of_later_statements() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let out = exec(&d, "USE SCHEMA staging", None).await.unwrap();
    assert!(matches!(&out[0], Outcome::Done { message: Some(msg), .. } if msg.contains("STAGING")));
    exec(&d, "SELECT 1", None).await.ok();
    let r = m.last("SELECT 1");
    assert_eq!((r.body["database"].as_str(), r.body["schema"].as_str()), (Some("SALES"), Some("STAGING")));

    exec(&d, "use database \"other\"", None).await.unwrap();
    exec(&d, "USE WAREHOUSE big_wh", None).await.unwrap();
    exec(&d, "USE ROLE analyst", None).await.unwrap();
    exec(&d, "SELECT 2", None).await.ok();
    let r = m.last("SELECT 2");
    assert_eq!(r.body["database"], "other");
    // The schema the server resolved for the new database.
    assert_eq!(r.body["schema"], "PUBLIC");
    assert_eq!(r.body["warehouse"], "BIG_WH");
    assert_eq!(r.body["role"], "ANALYST");
    assert_eq!(d.info().database.as_deref(), Some("other"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_a_running_statement() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "SELECT FOREVER");
    let d2 = d.clone();
    let task = tokio::spawn(async move { d2.execute("SELECT FOREVER", &ctx).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    run.cancel.cancel();
    let res = tokio::time::timeout(Duration::from_secs(2), task).await.expect("stops promptly").unwrap();
    assert!(format!("{:#}", res.err().unwrap()).contains("Cancelled"));
    eventually("the cancel request", || m.cancelled.lock().contains(&"h-forever".to_string())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_while_submitting_finds_the_statement_by_request_id() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "SELECT HANG");
    let d2 = d.clone();
    let task = tokio::spawn(async move { d2.execute("SELECT HANG", &ctx).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The driver's own cancel, as the app calls it.
    d.cancel();
    let res = tokio::time::timeout(Duration::from_secs(2), task).await.expect("stops promptly").unwrap();
    assert!(res.is_err());
    eventually("the cancel request", || m.cancelled.lock().contains(&"h-hang".to_string())).await;
    let hangs: Vec<Req> = m.log.lock().iter().filter(|r| r.statement() == "SELECT HANG").cloned().collect();
    assert_eq!(hangs.len(), 2);
    assert_eq!(hangs[0].query.split('&').next(), hangs[1].query.split('&').next());
    assert!(hangs[1].query.contains("retry=true") && hangs[1].query.contains("async=true"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_connections_refuse_writes() {
    let (m, url) = start().await;
    let mut c = config(&url);
    c.read_only = true;
    let d = sag_snowflake::connect(&c).await.unwrap();
    assert!(!d.capabilities().edit);
    assert!(exec(&d, "INSERT INTO T VALUES (1)", None).await.is_err());
    assert!(!m.statements().iter().any(|s| s.starts_with("INSERT")));
    assert!(exec(&d, "  -- note\nSELECT TYPES", None).await.is_ok());
    assert!(exec(&d, "SHOW TABLES IN SCHEMA \"SALES\".\"PUBLIC\"", None).await.is_ok());
    assert!(d.apply(&[]).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_objects_and_details() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let cat = d.catalog().await.unwrap();
    let names: Vec<&str> = cat.schemas.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["INFORMATION_SCHEMA", "PUBLIC", "STAGING"]);
    assert!(cat.schemas[0].system && !cat.schemas[1].system);
    let public = &cat.schemas[1];
    assert_eq!(public.count(ObjectKind::Table), Some(2));
    assert_eq!(public.count(ObjectKind::View), Some(1));
    assert_eq!(public.count(ObjectKind::Function), Some(1));
    assert_eq!(public.count(ObjectKind::Stage), Some(0));
    assert_eq!(cat.schemas[2].total(), 0);
    assert_eq!(cat.default_schema.as_deref(), Some("PUBLIC"));

    let tables = d
        .list_objects(&ListRequest {
            schema: Some("PUBLIC".into()),
            kind: Some(ObjectKind::Table),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(tables.len(), 2);
    assert_eq!((tables[0].name.as_str(), tables[0].row_estimate), ("ORDERS", Some(42)));
    assert_eq!(tables[0].comment.as_deref(), Some("Orders"));
    assert_eq!(tables[1].detail.as_deref(), Some("transient"));
    let filtered = d
        .list_objects(&ListRequest {
            schema: Some("PUBLIC".into()),
            kind: Some(ObjectKind::Table),
            filter: Some("tmp".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1);
    let funcs = d
        .list_objects(&ListRequest {
            schema: Some("PUBLIC".into()),
            kind: Some(ObjectKind::Function),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(funcs[0].detail.as_deref(), Some("(NUMBER)"));

    let t = d.table_details(&TableRef::new(Some("PUBLIC"), "ORDERS")).await.unwrap();
    assert_eq!(t.kind, Some(ObjectKind::Table));
    assert_eq!(t.row_estimate, Some(42));
    assert_eq!(t.comment.as_deref(), Some("Orders"));
    assert_eq!(t.primary_key, ["ID"]);
    assert_eq!(t.key_columns(), ["ID"]);
    let cols: Vec<(&str, &str)> = t.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str())).collect();
    assert_eq!(
        cols,
        [("ID", "NUMBER(38,0)"), ("CUSTOMER_ID", "NUMBER(38,0)"), ("NOTE", "VARCHAR(100)"), ("AT", "TIMESTAMP_NTZ(9)")]
    );
    assert_eq!(t.columns[0].pk, Some(1));
    assert!(!t.columns[0].nullable && t.columns[1].nullable);
    assert_eq!(t.columns[0].extra.as_deref(), Some("identity (1, 1)"));
    assert_eq!(t.columns[2].comment.as_deref(), Some("free text"));
    assert_eq!(t.columns[0].kind, ValueKind::Int);
    assert_eq!(t.columns[3].kind, ValueKind::Timestamp);
    assert_eq!(t.indexes.len(), 1);
    assert!(t.indexes[0].primary);
    let fk = &t.foreign_keys[0];
    assert_eq!(
        (fk.name.as_str(), fk.columns.as_slice(), fk.ref_columns.as_slice()),
        ("FK_CUST", &["CUSTOMER_ID".to_string()][..], &["ID".to_string()][..])
    );
    assert_eq!(fk.ref_table, TableRef::new(Some("PUBLIC"), "CUSTOMERS"));
    assert_eq!((fk.on_update.as_deref(), fk.on_delete.as_deref()), (None, Some("CASCADE")));
    assert!(t.ddl.as_deref().unwrap().starts_with("create or replace TABLE"));
    assert!(t.extra.iter().any(|(k, v)| k == "Owner" && v == "SYSADMIN"));
    let ddl_req = m.last("SELECT GET_DDL(");
    assert_eq!(ddl_req.statement(), "SELECT GET_DDL('TABLE', '\"SALES\".\"PUBLIC\".\"ORDERS\"', TRUE)");

    let def = d
        .definition(&ObjectRef {
            kind: Some(ObjectKind::Function),
            schema: Some("PUBLIC".into()),
            name: "ADD1".into(),
            table: None,
            detail: Some("(NUMBER)".into()),
        })
        .await
        .unwrap();
    assert!(def.is_some());
    assert_eq!(
        m.last("SELECT GET_DDL(").statement(),
        "SELECT GET_DDL('FUNCTION', '\"SALES\".\"PUBLIC\".\"ADD1\"(NUMBER)', TRUE)"
    );
    assert_eq!(d.count(&TableRef::new(Some("PUBLIC"), "ORDERS"), None).await.unwrap(), Some(42));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_database_schemas_are_qualified() {
    let (m, url) = start().await;
    let mut c = config(&url);
    c.database = String::new();
    let d = sag_snowflake::connect(&c).await.unwrap();
    assert_eq!(d.info().database, None);
    let cat = d.catalog().await.unwrap();
    let names: Vec<&str> = cat.schemas.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["\"my.db\".RAW", "SALES.INFORMATION_SCHEMA", "SALES.PUBLIC"]);
    assert!(cat.schemas[1].system);
    assert_eq!(cat.schemas[2].count(ObjectKind::Table), None);
    assert!(cat.schemas[2].counts.iter().any(|(k, _)| *k == ObjectKind::Table));

    let tables = d
        .list_objects(&ListRequest {
            schema: Some("SALES.PUBLIC".into()),
            kind: Some(ObjectKind::Table),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(tables[0].schema.as_deref(), Some("SALES.PUBLIC"));
    let t = tables[0].table_ref();
    assert_eq!(d.count(&t, Some("ID > 1")).await.unwrap(), Some(42));
    assert_eq!(m.last("SELECT COUNT(*)").statement(), "SELECT COUNT(*) FROM SALES.PUBLIC.ORDERS WHERE ID > 1");

    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "");
    let req = BrowseRequest { table: t.clone(), limit: Some(10), key_columns: vec!["ID".into()], ..Default::default() };
    let info = d.browse(&req, &ctx).await.unwrap();
    assert_eq!(info.sql, "SELECT * FROM SALES.PUBLIC.ORDERS LIMIT 10");
    assert_eq!(info.key, [("ID".to_string(), 0)]);
    assert_eq!(rows_of(&run.outcomes()[0]).1.len(), 2);

    let details = d.table_details(&t).await.unwrap();
    assert_eq!(details.primary_key, ["ID"]);
    // References into the same database are named the way the catalog names schemas.
    assert_eq!(details.foreign_keys[0].ref_table, TableRef::new(Some("SALES.PUBLIC"), "CUSTOMERS"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_runs_one_atomic_script() {
    let (m, url) = start().await;
    let d = connect(&url).await;
    let t = TableRef::new(Some("PUBLIC"), "ORDERS");
    let changes = vec![
        Change::Update {
            table: t.clone(),
            key: vec![("ID".into(), Value::Int(1))],
            values: vec![("NOTE".into(), Value::Text("it's $$ money".into()))],
        },
        Change::Insert { table: t.clone(), values: vec![("ID".into(), Value::Int(9))] },
        Change::Delete { table: t.clone(), key: vec![("ID".into(), Value::Int(2))] },
    ];
    assert_eq!(d.apply(&changes).await.unwrap(), 3);
    let script = m.last("EXECUTE IMMEDIATE").statement().to_string();
    // `$$` inside a value: the block travels as an escaped string literal.
    assert!(script.starts_with("EXECUTE IMMEDIATE '"), "{script}");
    assert_eq!(script.matches("SQLROWCOUNT != 1").count(), 3);
    assert!(script.contains("UPDATE PUBLIC.ORDERS SET NOTE = ''it''''s $$ money'' WHERE ID = 1"), "{script}");

    let fail = vec![Change::Delete {
        table: TableRef::new(Some("PUBLIC"), "FAILME"),
        key: vec![("ID".into(), Value::Int(1))],
    }];
    let err = d.apply(&fail).await.err().unwrap();
    assert!(format!("{err:#}").contains("Nothing was saved: change 1 affected 0 rows"), "{err:#}");
    let script = m.last("EXECUTE IMMEDIATE").statement().to_string();
    assert!(script.starts_with("EXECUTE IMMEDIATE $$\nBEGIN"), "{script}");
}
