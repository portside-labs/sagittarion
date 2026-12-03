//! The [`Driver`] over the helper: user statements stream on the main lane, metadata runs as batches of
//! small queries on the meta lane.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use parking_lot::Mutex;
use sag_core::*;
use serde_json::{Map, Value as Json, json};

use crate::protocol::{AgentClient, ColumnHeader, Message, parse_message, split_id};
use crate::rows::{OwnedValue, RowsSeed, RowsState};

const ROWID_NAMES: [&str; 3] = ["rowid", "oid", "_rowid_"];

/// What keeps the helper running.
pub(crate) enum Process {
    Ssh { _session: Arc<sag_ssh::SshSession>, status: sag_ssh::ExecStatus },
    Local { child: Box<Mutex<Option<tokio::process::Child>>> },
}

/// An SQLite file opened by the helper.
pub struct RemoteSqlite {
    client: Arc<AgentClient>,
    process: Process,
    info: ServerInfo,
    read_only: bool,
    /// The request running on the main lane, for cancel.
    current: Mutex<Option<u64>>,
    closed: Mutex<bool>,
}

/// Rows of one metadata query, or its error.
type MetaResult = Result<Vec<Vec<Value>>, String>;

impl RemoteSqlite {
    /// Opens `config.path` in the helper.
    pub(crate) async fn open(
        client: Arc<AgentClient>,
        process: Process,
        config: &ConnectionConfig,
        where_label: &str,
        interpreter: &str,
    ) -> anyhow::Result<RemoteSqlite> {
        let path = config.path.trim();
        if path.is_empty() {
            bail!("Choose a database file");
        }
        let foreign_keys = config.option_bool(opt::FOREIGN_KEYS);
        let body = json!({
            "path": path,
            "readonly": config.read_only,
            "create": config.option_bool(opt::CREATE),
            "foreign_keys": foreign_keys,
        });
        let Json::Object(body) = body else { unreachable!() };
        let r = client.call("open", body).await?;
        let s = |k: &str| r.get(k).and_then(Json::as_str).unwrap_or("").to_string();
        let n = |k: &str| r.get(k).and_then(Json::as_u64);
        let full = s("path");
        let name = Some(s("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| file_name(&full));
        let mut details = vec![("Path".to_string(), full.clone()), ("Host".to_string(), where_label.to_string())];
        if let Some(sz) = n("size") {
            details.push(("File size".into(), format::bytes(sz)));
        }
        if let (Some(pc), Some(ps)) = (n("page_count"), n("page_size")) {
            details.push(("Pages".into(), format!("{} × {}", format::group_digits(pc), format::bytes(ps))));
        }
        details.push(("Journal mode".into(), s("journal")));
        details.push(("Encoding".into(), s("encoding")));
        details.push(("Helper".into(), format!("{interpreter} {} on {}", s("python"), s("host"))));
        if foreign_keys {
            details.push(("Foreign keys".into(), "Enforced".into()));
        }
        if config.read_only {
            details.push(("Mode".into(), "Read only".into()));
        } else if r.get("writable").and_then(Json::as_bool) == Some(false) {
            details.push(("Mode".into(), "The file is not writable by this user".into()));
        }
        let info = ServerInfo {
            version: format!("SQLite {}", s("sqlite")),
            label: format!("{name} on {where_label}"),
            details,
            read_only: config.read_only,
            database: Some(name),
        };
        Ok(RemoteSqlite {
            client,
            process,
            info,
            read_only: config.read_only,
            current: Mutex::new(None),
            closed: Mutex::new(false),
        })
    }

    /// Runs small queries on the meta lane (or the main lane when it is idle).
    async fn meta(&self, queries: Vec<(String, Vec<Json>)>) -> anyhow::Result<Vec<MetaResult>> {
        let qs: Vec<Json> = queries.into_iter().map(|(sql, params)| json!({"sql": sql, "params": params})).collect();
        let mut body = Map::new();
        body.insert("queries".into(), Json::Array(qs));
        let r = self.client.call("meta", body).await?;
        let Some(Json::Array(results)) = r.get("results") else { bail!("malformed reply from the SQLite helper") };
        Ok(results
            .iter()
            .map(|res| {
                if let Some(e) = res.get("error").and_then(Json::as_str) {
                    return Err(e.to_string());
                }
                let rows: Vec<Vec<OwnedValue>> = serde_json::from_value(res.get("rows").cloned().unwrap_or(Json::Null))
                    .map_err(|e| e.to_string())?;
                Ok(rows.into_iter().map(|r| r.into_iter().map(|v| v.0).collect()).collect())
            })
            .collect())
    }

    /// One metadata query whose error is the method's error.
    async fn meta1(&self, sql: String, params: Vec<Json>) -> anyhow::Result<Vec<Vec<Value>>> {
        let mut r = self.meta(vec![(sql, params)]).await?;
        r.pop().unwrap_or(Ok(Vec::new())).map_err(|e| DbError::new(e).into())
    }

    /// Runs a statement on the main lane, streaming what it produces into `ctx`.
    async fn exec_into(&self, sql: &str, ctx: &ExecContext, table: Option<&TableRef>) -> anyhow::Result<()> {
        let mut body = Map::new();
        body.insert("sql".into(), Json::from(sql));
        body.insert("max_rows".into(), ctx.max_rows.map(Json::from).unwrap_or(Json::Null));
        body.insert("read_only".into(), Json::from(ctx.read_only));
        if let Some(t) = table {
            body.insert("table".into(), json!({"schema": schema_of(t), "name": t.name}));
        }
        let mut req = self.client.begin("exec", body)?;
        let id = req.id;
        *self.current.lock() = Some(id);
        let token = ctx.cancel_token().clone();
        let client = self.client.clone();
        let watcher = tokio::spawn(async move {
            token.cancelled().await;
            client.cancel(Some(id));
        });
        let res = stream(&mut req, ctx, table).await;
        watcher.abort();
        *self.current.lock() = None;
        res
    }

    async fn details(&self, t: &TableRef) -> anyhow::Result<TableDetails> {
        let db = schema_of(t);
        let qdb = q(&db);
        let master = master_of(&db);
        let qn = q(&t.name);
        let name_param = vec![Json::from(t.name.as_str())];
        let mut r = self
            .meta(vec![
                (
                    format!("SELECT type, sql, name FROM {master} WHERE name = ? COLLATE NOCASE AND type IN ('table','view')"),
                    name_param.clone(),
                ),
                (format!("PRAGMA {qdb}.table_xinfo({qn})"), vec![]),
                (format!("PRAGMA {qdb}.table_info({qn})"), vec![]),
                (format!("PRAGMA {qdb}.index_list({qn})"), vec![]),
                (format!("PRAGMA {qdb}.foreign_key_list({qn})"), vec![]),
                (
                    format!("SELECT name, sql FROM {master} WHERE type = 'trigger' AND tbl_name = ? COLLATE NOCASE ORDER BY name"),
                    name_param,
                ),
            ])
            .await?
            .into_iter();
        let mut next = || r.next().unwrap_or(Ok(Vec::new()));
        let found = next().map_err(DbError::new)?;
        let Some(row) = found.first() else { bail!("No such table or view: {}", t.display()) };
        let typ = text(row, 0).unwrap_or_default();
        let sql = text(row, 1).unwrap_or_default();
        let name = text(row, 2).unwrap_or_else(|| t.name.clone());
        let xinfo = next().unwrap_or_default();
        let info = next().unwrap_or_default();
        let index_list = next().unwrap_or_default();
        let fks = next().unwrap_or_default();
        let triggers = next().map_err(DbError::new)?;

        let up = sql.to_ascii_uppercase();
        let is_view = typ == "view";
        let is_virtual = up.starts_with("CREATE VIRTUAL TABLE");
        let without_rowid = up.contains("WITHOUT ROWID");
        let mut d = TableDetails {
            table: TableRef::new((db != "main").then_some(db.as_str()), name.clone()),
            kind: Some(if is_view { ObjectKind::View } else { ObjectKind::Table }),
            ..Default::default()
        };
        // table_xinfo (3.26+) also lists generated and hidden columns; older SQLite ignores the pragma.
        let have_xinfo = !xinfo.is_empty();
        let cols = if have_xinfo { xinfo } else { info };
        let mut pk: Vec<(u32, String)> = Vec::new();
        for c in &cols {
            let hidden = if have_xinfo { int(c, 6).unwrap_or(0) } else { 0 };
            if hidden == 1 {
                continue;
            }
            let cname = text(c, 1).unwrap_or_default();
            let data_type = text(c, 2).unwrap_or_default();
            let pkpos = int(c, 5).unwrap_or(0).max(0) as u32;
            if pkpos > 0 {
                pk.push((pkpos, cname.clone()));
            }
            let generated = hidden == 2 || hidden == 3;
            let mut extra = None;
            if generated {
                extra = Some(if hidden == 3 { "generated (stored)" } else { "generated (virtual)" }.to_string());
            } else if pkpos > 0 && data_type.eq_ignore_ascii_case("INTEGER") && !without_rowid {
                extra = Some(
                    if up.contains("AUTOINCREMENT") { "rowid alias, autoincrement" } else { "rowid alias" }.to_string(),
                );
            }
            d.columns.push(ColumnInfo {
                kind: ValueKind::from_type_name(&data_type),
                name: cname,
                data_type,
                nullable: int(c, 3) != Some(1) && pkpos == 0,
                default: text(c, 4),
                pk: (pkpos > 0).then_some(pkpos),
                extra,
                read_only: generated,
                comment: None,
            });
        }
        pk.sort();
        d.primary_key = pk.into_iter().map(|(_, n)| n).collect();
        if !is_view && !without_rowid && !is_virtual {
            d.rowid = ROWID_NAMES
                .iter()
                .find(|r| !d.columns.iter().any(|c| c.name.eq_ignore_ascii_case(r)))
                .map(|s| s.to_string());
        }
        if without_rowid {
            d.extra.push(("Rowid".into(), "WITHOUT ROWID".into()));
        }
        if up.contains(") STRICT") || up.ends_with(" STRICT") || up.contains(" STRICT,") {
            d.extra.push(("Typing".into(), "STRICT".into()));
        }
        if is_virtual {
            let module = sql
                .split_whitespace()
                .skip_while(|w| !w.eq_ignore_ascii_case("USING"))
                .nth(1)
                .unwrap_or("")
                .split('(')
                .next()
                .unwrap_or("");
            d.extra.push(("Virtual table".into(), module.to_string()));
        }

        let mut ddl = format!("{};", sql.trim_end_matches(';'));
        if !is_view {
            // index_list: seq, name, unique, origin (3.8.9+), partial (3.8.9+).
            let mut idx = index_list;
            idx.sort_by_key(|r| int(r, 0).unwrap_or(0));
            let mut queries = Vec::new();
            for r in &idx {
                let qi = q(&text(r, 1).unwrap_or_default());
                queries.push((format!("PRAGMA {qdb}.index_xinfo({qi})"), vec![]));
                queries.push((format!("PRAGMA {qdb}.index_info({qi})"), vec![]));
                queries.push((
                    format!("SELECT sql FROM {master} WHERE type = 'index' AND name = ?"),
                    vec![Json::from(text(r, 1).unwrap_or_default())],
                ));
            }
            let mut res = if queries.is_empty() { Vec::new() } else { self.meta(queries).await? }.into_iter();
            for r in &idx {
                let iname = text(r, 1).unwrap_or_default();
                let xinfo = res.next().and_then(Result::ok).unwrap_or_default();
                let info = res.next().and_then(Result::ok).unwrap_or_default();
                let def = res.next().and_then(Result::ok).and_then(|rows| rows.first().and_then(|r| text(r, 0)));
                // index_xinfo: seqno, cid, name, desc, coll, key; index_info: seqno, cid, name.
                let cols: Vec<&Vec<Value>> = if xinfo.is_empty() {
                    info.iter().collect()
                } else {
                    xinfo.iter().filter(|c| int(c, 5) == Some(1)).collect()
                };
                let columns = cols
                    .into_iter()
                    .map(|c| match int(c, 1) {
                        Some(-2) => "<expression>".to_string(),
                        Some(-1) => "rowid".to_string(),
                        _ => text(c, 2).unwrap_or_default(),
                    })
                    .collect();
                if let Some(def) = &def {
                    ddl.push_str(&format!("\n{};", def.trim_end_matches(';')));
                }
                let origin = text(r, 3).unwrap_or_default();
                d.indexes.push(IndexInfo {
                    name: iname,
                    columns,
                    unique: int(r, 2) == Some(1),
                    primary: origin == "pk",
                    method: Some(match origin.as_str() {
                        "pk" => "primary key".to_string(),
                        "u" => "unique constraint".to_string(),
                        _ if int(r, 4) == Some(1) => "partial".to_string(),
                        _ => "btree".to_string(),
                    }),
                    definition: def,
                });
            }
            // foreign_key_list: id, seq, table, from, to, on_update, on_delete, match.
            let mut fks = fks;
            fks.sort_by_key(|r| (int(r, 0).unwrap_or(0), int(r, 1).unwrap_or(0)));
            let mut cur: Option<(i64, ForeignKeyInfo)> = None;
            for r in &fks {
                let id = int(r, 0).unwrap_or(0);
                if cur.as_ref().map(|(i, _)| *i != id).unwrap_or(true) {
                    if let Some((_, fk)) = cur.take() {
                        d.foreign_keys.push(fk);
                    }
                    cur = Some((
                        id,
                        ForeignKeyInfo {
                            name: format!("fk_{name}_{id}"),
                            columns: Vec::new(),
                            ref_table: TableRef::new(
                                (db != "main").then_some(db.as_str()),
                                text(r, 2).unwrap_or_default(),
                            ),
                            ref_columns: Vec::new(),
                            on_update: text(r, 5),
                            on_delete: text(r, 6),
                        },
                    ));
                }
                let fk = &mut cur.as_mut().unwrap().1;
                fk.columns.push(text(r, 3).unwrap_or_default());
                fk.ref_columns.push(text(r, 4).unwrap_or_default());
            }
            if let Some((_, fk)) = cur {
                d.foreign_keys.push(fk);
            }
        }
        for r in &triggers {
            let def = text(r, 1);
            if let Some(def) = &def {
                ddl.push_str(&format!("\n{};", def.trim_end_matches(';')));
            }
            d.triggers.push(TriggerInfo {
                name: text(r, 0).unwrap_or_default(),
                timing: def.as_deref().and_then(trigger_timing),
                definition: def,
            });
        }
        d.ddl = Some(ddl);
        Ok(d)
    }
}

/// Reads one exec request's messages into `ctx`.
async fn stream(req: &mut crate::protocol::Request, ctx: &ExecContext, table: Option<&TableRef>) -> anyhow::Result<()> {
    let mut writer: Option<(RowWriter, Vec<bool>)> = None;
    let mut state = RowsState::default();
    let mut truncated_blobs = 0u64;
    let mut told_cancel = false;
    let result = loop {
        let line = req.next().await?;
        let Some((_, rest)) = split_id(&line) else { continue };
        match parse_message(rest)? {
            Some(Message::Columns(cols)) => {
                if let Some((w, _)) = writer.take() {
                    w.finish(false);
                }
                truncated_blobs += state.truncated_blobs;
                state = RowsState::default();
                let metas: Vec<ColumnMeta> = cols.iter().map(|h| column_meta(h, table)).collect();
                let bools = metas.iter().map(|c| c.kind == ValueKind::Bool).collect();
                writer = Some((ctx.rows(metas), bools));
            }
            Some(Message::Rows(raw)) => {
                let Some((w, bools)) = writer.as_mut() else { continue };
                if state.stopped {
                    continue;
                }
                let mut de = serde_json::Deserializer::from_slice(raw);
                serde::de::DeserializeSeed::deserialize(
                    RowsSeed { writer: w, bool_cols: bools, state: &mut state },
                    &mut de,
                )
                .context("malformed rows from the SQLite helper")?;
                if state.stopped && !w.is_full() && !told_cancel {
                    // Cancelled while reading: stop the helper too.
                    req.client().cancel(Some(req.id));
                    told_cancel = true;
                }
            }
            Some(Message::End { more }) => {
                if let Some((w, _)) = writer.take() {
                    w.finish(more);
                }
            }
            Some(Message::Done { changes, verb, ms }) => {
                let affected = matches!(verb.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH")
                    .then_some(changes.unwrap_or(0));
                let message =
                    matches!(verb.as_str(), "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE")
                        .then_some(verb);
                let elapsed = Duration::from_secs_f64(ms.unwrap_or(0.0).max(0.0) / 1000.0);
                ctx.done(affected, message, elapsed);
            }
            Some(Message::Final(m)) => break req.client().final_result(m),
            None => {}
        }
    };
    if let Some((w, _)) = writer.take() {
        w.finish(false);
    }
    truncated_blobs += state.truncated_blobs;
    if truncated_blobs > 0 {
        ctx.notice(format!(
            "{truncated_blobs} blob value(s) larger than 1 MiB were loaded as their first 64 KiB only. Do not save them back from this result."
        ));
    }
    match result {
        Ok(_) => Ok(()),
        Err(_) if ctx.is_cancelled() => bail!("Cancelled"),
        Err(e) => Err(e),
    }
}

fn column_meta(h: &ColumnHeader, table: Option<&TableRef>) -> ColumnMeta {
    let mut c = match h.decl.as_deref().filter(|d| !d.trim().is_empty()) {
        Some(d) => ColumnMeta::typed(&h.name, d),
        None => ColumnMeta::new(
            &h.name,
            "",
            match h.value_type.as_deref() {
                Some("int") => ValueKind::Int,
                Some("real") => ValueKind::Float,
                Some("blob") => ValueKind::Binary,
                _ => ValueKind::Text,
            },
        ),
    };
    if h.src
        && let Some(t) = table
    {
        let db = schema_of(t);
        c.source = Some(ColumnSource {
            table: TableRef::new((db != "main").then_some(db.as_str()), t.name.clone()),
            column: h.name.clone(),
        });
    }
    c
}

fn q(s: &str) -> String {
    Dialect::Sqlite.quote_ident(s)
}

fn schema_of(t: &TableRef) -> String {
    t.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into())
}

/// The schema table of an attached database (`sqlite_schema` needs SQLite 3.33; remote hosts can be older).
fn master_of(db: &str) -> String {
    if db.eq_ignore_ascii_case("temp") {
        format!("{}.sqlite_temp_master", q(db))
    } else {
        format!("{}.sqlite_master", q(db))
    }
}

/// The last part of a path from a helper that does not name the file itself (either separator, since
/// the host may be Windows).
fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or(path).to_string()
}

fn text(row: &[Value], i: usize) -> Option<String> {
    row.get(i).and_then(value_string)
}

fn int(row: &[Value], i: usize) -> Option<i64> {
    row.get(i).and_then(value_i64)
}

/// `BEFORE INSERT`, `AFTER UPDATE OF a`... from a trigger's SQL.
pub(crate) fn trigger_timing(sql: &str) -> Option<String> {
    let words: Vec<&str> = sql.split_whitespace().collect();
    let is = |w: &str, k: &str| w.eq_ignore_ascii_case(k);
    let i = words.iter().position(|w| is(w, "BEFORE") || is(w, "AFTER") || is(w, "INSTEAD"))?;
    let end = words[i..].iter().position(|w| is(w, "ON")).map(|p| p + i)?;
    Some(
        words[i..end]
            .iter()
            .enumerate()
            .map(
                |(j, w)| {
                    if j == 0 || !w.chars().any(|c| c.is_lowercase()) { w.to_ascii_uppercase() } else { w.to_string() }
                },
            )
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[async_trait]
impl Driver for RemoteSqlite {
    fn kind(&self) -> DbKind {
        DbKind::Sqlite
    }

    fn info(&self) -> ServerInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Sqlite,
            object_kinds: vec![ObjectKind::Table, ObjectKind::View, ObjectKind::Index, ObjectKind::Trigger],
            edit: !self.read_only,
            transactions: true,
            explain: Some("EXPLAIN QUERY PLAN "),
            sql_filter: true,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        let dbs = self.meta1("PRAGMA database_list".into(), vec![]).await?;
        let names: Vec<String> = dbs.iter().filter_map(|r| text(r, 1)).collect();
        let queries = names
            .iter()
            .map(|n| {
                (
                    format!(
                        "SELECT type, count(*) FROM {} WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\' GROUP BY type",
                        master_of(n)
                    ),
                    vec![],
                )
            })
            .collect();
        let counts = self.meta(queries).await?;
        let mut schemas = Vec::new();
        for (name, counts) in names.into_iter().zip(counts) {
            let counts = counts.unwrap_or_default();
            let get = |t: &str| {
                counts.iter().find(|r| text(r, 0).as_deref() == Some(t)).and_then(|r| int(r, 1)).unwrap_or(0).max(0)
                    as u64
            };
            let total = get("table") + get("view") + get("index") + get("trigger");
            if name == "temp" && total == 0 {
                continue;
            }
            schemas.push(SchemaSummary {
                counts: vec![
                    (ObjectKind::Table, Some(get("table"))),
                    (ObjectKind::View, Some(get("view"))),
                    (ObjectKind::Index, Some(get("index"))),
                    (ObjectKind::Trigger, Some(get("trigger"))),
                ],
                system: false,
                name,
            });
        }
        let flat = schemas.len() <= 1;
        Ok(Catalog { schemas, default_schema: Some("main".into()), flat })
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        let db = req.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into());
        let kind = req.kind.unwrap_or(ObjectKind::Table);
        let typ = match kind {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::Index => "index",
            ObjectKind::Trigger => "trigger",
            _ => return Ok(Vec::new()),
        };
        let mut sql = format!(
            "SELECT name, tbl_name, substr(sql, 1, 40) FROM {} WHERE type = '{typ}' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
            master_of(&db)
        );
        let mut params = Vec::new();
        if let Some(f) = req.filter.as_deref().filter(|f| !f.is_empty()) {
            sql.push_str(" AND name LIKE ?");
            params.push(Json::from(format!("%{f}%")));
        }
        sql.push_str(" ORDER BY name COLLATE NOCASE");
        if let Some(l) = req.limit {
            sql.push_str(&format!(" LIMIT {l}"));
        }
        let rows = self.meta1(sql, params).await?;
        let schema = (db != "main").then_some(db.as_str());
        Ok(rows
            .into_iter()
            .map(|r| {
                let mut o = ObjectSummary::new(kind, schema, text(&r, 0).unwrap_or_default());
                if matches!(kind, ObjectKind::Index | ObjectKind::Trigger) {
                    o.table = text(&r, 1);
                }
                if kind == ObjectKind::Table
                    && text(&r, 2).is_some_and(|s| s.to_ascii_uppercase().starts_with("CREATE VIRTUAL"))
                {
                    o.detail = Some("virtual".into());
                }
                o
            })
            .collect())
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        self.details(table).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        if matches!(obj.kind, Some(ObjectKind::Table) | Some(ObjectKind::View)) {
            let t = TableRef::new(obj.schema.as_deref(), obj.name.clone());
            return Ok(self.details(&t).await?.ddl);
        }
        let db = obj.schema.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into());
        let rows = self
            .meta1(format!("SELECT sql FROM {} WHERE name = ?", master_of(&db)), vec![Json::from(obj.name.as_str())])
            .await?;
        Ok(rows.first().and_then(|r| text(r, 0)).map(|s| format!("{};", s.trim_end_matches(';'))))
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        self.exec_into(sql, ctx, None).await
    }

    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        // As the trait's default, but naming the table so the helper can attach declared types and sources.
        let (sql, mut key) = Dialect::Sqlite.browse_sql(req);
        let mut ctx = ctx.clone();
        ctx.statement = sql.clone();
        ctx.max_rows = req.limit;
        self.exec_into(&sql, &ctx, Some(&req.table)).await?;
        complete_browse_key(req, &ctx, &mut key);
        Ok(BrowseInfo { sql, key })
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        let rows = self.meta1(Dialect::Sqlite.count_sql(table, filter), vec![]).await?;
        Ok(rows.first().and_then(|r| int(r, 0)).map(|n| n.max(0) as u64))
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        if self.read_only {
            bail!("This connection is read only");
        }
        let sqls: Vec<String> = changes.iter().map(|c| Dialect::Sqlite.change_sql(c)).collect();
        let statements: Vec<Json> = changes
            .iter()
            .zip(&sqls)
            .map(|(c, sql)| json!({"sql": sql, "one": !matches!(c, Change::Insert { .. })}))
            .collect();
        let mut body = Map::new();
        body.insert("statements".into(), Json::Array(statements));
        let m = self.client.call_final("apply", body).await?;
        if m.get("ok").and_then(Json::as_bool) == Some(true) {
            return Ok(m.get("applied").and_then(Json::as_u64).unwrap_or(changes.len() as u64));
        }
        let err = crate::protocol::error_of(&m);
        match m.get("change").and_then(Json::as_u64) {
            Some(i) if m.get("sqlite").and_then(Json::as_bool) == Some(true) => {
                let sql = sqls.get(i as usize).cloned().unwrap_or_default();
                Err(err.context(format!("Change {} of {} failed; nothing was applied.\n{sql}", i + 1, changes.len())))
            }
            _ => Err(err),
        }
    }

    fn in_transaction(&self) -> bool {
        self.client.in_transaction()
    }

    fn cancel(&self) {
        let current = *self.current.lock();
        self.client.cancel(current);
    }

    async fn close(&self) {
        {
            let mut c = self.closed.lock();
            if *c {
                return;
            }
            *c = true;
        }
        if !self.client.is_closed() {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.client.call("close", Map::new())).await;
        }
        self.client.shutdown();
        match &self.process {
            Process::Ssh { status, .. } => {
                let _ = tokio::time::timeout(Duration::from_secs(2), status.wait()).await;
                status.close().await;
            }
            Process::Local { child } => {
                let ch = child.lock().take();
                if let Some(mut ch) = ch
                    && tokio::time::timeout(Duration::from_secs(2), ch.wait()).await.is_err()
                {
                    let _ = ch.kill().await;
                }
            }
        }
    }
}

impl Drop for RemoteSqlite {
    fn drop(&mut self) {
        // Dropping the client closes the helper's stdin, which makes it exit; close the SSH channel too.
        self.client.shutdown();
        if let Process::Ssh { status, .. } = &self.process
            && !*self.closed.lock()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            let status = status.clone();
            h.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), status.wait()).await;
                status.close().await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(
            trigger_timing("CREATE TRIGGER t AFTER UPDATE OF a ON x BEGIN SELECT 1; END").as_deref(),
            Some("AFTER UPDATE OF a")
        );
        assert_eq!(
            trigger_timing("create trigger t instead of insert on v begin select 1; end").as_deref(),
            Some("INSTEAD of insert")
        );
        assert_eq!(master_of("main"), "\"main\".sqlite_master");
        assert_eq!(master_of("temp"), "\"temp\".sqlite_temp_master");
        assert_eq!(file_name("/home/me/t.db"), "t.db");
        assert_eq!(file_name("C:\\Users\\me\\t.db"), "t.db");
        assert_eq!(file_name("t.db"), "t.db");
        let h = ColumnHeader { name: "n".into(), value_type: Some("real".into()), decl: None, src: false };
        assert_eq!(column_meta(&h, None).kind, ValueKind::Float);
        let h =
            ColumnHeader { name: "n".into(), value_type: Some("int".into()), decl: Some("BOOLEAN".into()), src: true };
        let t = TableRef::bare("t");
        let c = column_meta(&h, Some(&t));
        assert_eq!(c.kind, ValueKind::Bool);
        assert_eq!(c.source.unwrap().table, TableRef::bare("t"));
        let h = ColumnHeader { name: "__sag_rowid".into(), value_type: Some("int".into()), decl: None, src: false };
        assert!(column_meta(&h, None).hidden);
    }
}
