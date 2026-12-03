//! Turns a parsed mongosh statement into a [`Cmd`]: what to send and how to show the answer.

use mongodb::bson::{Bson, Document, doc};

use crate::parse::{Expr, ParseError, Statement, eval};

type PResult<T> = Result<T, ParseError>;

/// How a command's reply is shown.
#[derive(Debug, Clone, PartialEq)]
pub enum Show {
    /// One `(field, value)` row per top-level field.
    Fields,
    /// No rows; a message.
    Message(String),
    /// The documents of an array field, as a table.
    Array(&'static str),
    /// One field's value as a single `value` row.
    Value(&'static str),
    /// The elements of an array field as `value` rows (`distinct`).
    Values(&'static str),
    /// A `findAndModify` reply: its `value` document.
    Modified,
    /// A `createIndexes` reply.
    Indexes(Vec<String>),
    /// `drop`: a message, also when the collection did not exist.
    Drop(String),
}

/// How the row limit is pushed down to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// The `limit` field of a `find` command.
    Find,
    /// A `$limit` stage appended to an aggregation.
    Pipeline,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CountHow {
    /// A command answering `{n: …}`.
    Command(Document),
    /// An aggregation ending in `$group {n: {$sum: 1}}`.
    Pipeline(Document),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    ShowDbs,
    ShowCollections {
        db: String,
    },
    Use(String),
    /// A text answer known without asking the server (`db.getName()`).
    Value(String),
    Command {
        db: String,
        cmd: Document,
        show: Show,
        write: bool,
    },
    Cursor {
        db: String,
        cmd: Document,
        limit: Limit,
        write: bool,
    },
    Count {
        db: String,
        how: CountHow,
    },
    Insert {
        db: String,
        coll: String,
        docs: Vec<Document>,
        many: bool,
        opts: Document,
    },
    Update {
        db: String,
        coll: String,
        filter: Document,
        update: Bson,
        many: bool,
        replace: bool,
        opts: Document,
    },
    Delete {
        db: String,
        coll: String,
        filter: Document,
        many: bool,
        opts: Document,
    },
}

impl Cmd {
    /// Whether the command changes data (refused on read-only connections).
    pub fn writes(&self) -> bool {
        match self {
            Cmd::Command { write, .. } | Cmd::Cursor { write, .. } => *write,
            Cmd::Insert { .. } | Cmd::Update { .. } | Cmd::Delete { .. } => true,
            _ => false,
        }
    }

    /// A short name for errors ("insertOne", "runCommand"...).
    pub fn describe(&self) -> String {
        match self {
            Cmd::Command { cmd, .. } | Cmd::Cursor { cmd, .. } => cmd.keys().next().cloned().unwrap_or_default(),
            Cmd::Insert { .. } => "insert".into(),
            Cmd::Update { .. } => "update".into(),
            Cmd::Delete { .. } => "delete".into(),
            _ => String::new(),
        }
    }
}

/// Commands that only read (the rest are refused on read-only connections). Lower case.
const READ_COMMANDS: &[&str] = &[
    "aggregate",
    "buildinfo",
    "collstats",
    "connectionstatus",
    "connpoolstats",
    "count",
    "currentop",
    "datasize",
    "dbhash",
    "dbstats",
    "distinct",
    "explain",
    "features",
    "find",
    "getcmdlineopts",
    "getdefaultrwconcern",
    "getlog",
    "getmore",
    "getparameter",
    "hello",
    "hostinfo",
    "ismaster",
    "listcollections",
    "listcommands",
    "listdatabases",
    "listindexes",
    "listsearchindexes",
    "listshards",
    "lockinfo",
    "ping",
    "replsetgetconfig",
    "replsetgetstatus",
    "rolesinfo",
    "serverstatus",
    "top",
    "usersinfo",
    "validate",
    "whatsmyuri",
];

/// Whether a database command (its document) changes data.
pub fn command_writes(cmd: &Document) -> bool {
    let Some((name, value)) = cmd.iter().next() else { return false };
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "aggregate" => pipeline_writes(cmd.get_array("pipeline").map(|a| a.as_slice()).unwrap_or(&[])),
        "explain" => false,
        "profile" => !matches!(value, Bson::Int32(-1) | Bson::Int64(-1) | Bson::Double(-1.0)),
        _ => READ_COMMANDS.binary_search(&lower.as_str()).is_err(),
    }
}

/// Whether an aggregation pipeline writes (`$out`, `$merge`).
pub fn pipeline_writes(stages: &[Bson]) -> bool {
    stages.iter().any(|s| match s {
        Bson::Document(d) => d.contains_key("$out") || d.contains_key("$merge"),
        _ => false,
    })
}

/// A flattened member/call chain.
#[derive(Debug, Clone)]
enum Seg {
    Prop(String, usize),
    Call(Vec<Expr>, usize),
    Index(usize),
}

fn flatten(e: Expr, segs: &mut Vec<Seg>) -> Expr {
    match e {
        Expr::Member(obj, name, pos) => {
            let root = flatten(*obj, segs);
            segs.push(Seg::Prop(name, pos));
            root
        }
        Expr::Call(callee, args, pos) => {
            let root = flatten(*callee, segs);
            segs.push(Seg::Call(args, pos));
            root
        }
        Expr::Index(obj, _, pos) => {
            let root = flatten(*obj, segs);
            segs.push(Seg::Index(pos));
            root
        }
        other => other,
    }
}

pub fn interpret(stmt: Statement, current_db: &str) -> PResult<Cmd> {
    match stmt {
        Statement::Show(what, pos) => show(&what, pos, current_db),
        Statement::Use(db, pos) => {
            check_db_name(&db, pos)?;
            Ok(Cmd::Use(db))
        }
        Statement::Expr(e) => expr(e, current_db),
    }
}

fn check_db_name(db: &str, pos: usize) -> PResult<()> {
    if db.is_empty()
        || db.len() > 63
        || db.contains(['/', '\\', '.', ' ', '"', '$', '*', '<', '>', ':', '|', '?', '\0'])
    {
        return Err(ParseError::new(format!("Invalid database name '{db}'"), pos));
    }
    Ok(())
}

fn show(what: &str, pos: usize, db: &str) -> PResult<Cmd> {
    let db = db.to_string();
    Ok(match what.to_ascii_lowercase().as_str() {
        "dbs" | "databases" => Cmd::ShowDbs,
        "collections" | "tables" => Cmd::ShowCollections { db },
        "users" => Cmd::Command { db, cmd: doc! {"usersInfo": 1}, show: Show::Array("users"), write: false },
        "roles" => Cmd::Command { db, cmd: doc! {"rolesInfo": 1}, show: Show::Array("roles"), write: false },
        "profile" => Cmd::Cursor {
            db,
            cmd: doc! {"find": "system.profile", "filter": {}, "sort": {"ts": -1}, "limit": 5},
            limit: Limit::Find,
            write: false,
        },
        _ => {
            return Err(ParseError::new(
                format!(
                    "Unknown `show {what}`; supported: show dbs, show collections, show users, show roles, show profile"
                ),
                pos,
            ));
        }
    })
}

fn expr(e: Expr, current_db: &str) -> PResult<Cmd> {
    let start = e.pos();
    let mut segs = Vec::new();
    let root = flatten(e, &mut segs);
    match &root {
        Expr::Ident(name, _) if name == "db" => db_chain(current_db.to_string(), &mut segs.into_iter().peekable()),
        Expr::Ident(name, _) if matches!(name.as_str(), "printjson" | "print" | "printjsononeline" | "console") => {
            // printjson(db.x.findOne()) / console.log(...)
            let mut it = segs.into_iter();
            let mut first = it.next();
            if name == "console" {
                if !matches!(&first, Some(Seg::Prop(p, _)) if p == "log") {
                    return Err(ParseError::new("Unsupported expression", start));
                }
                first = it.next();
            }
            match (first, it.next()) {
                (Some(Seg::Call(mut args, _)), None) if args.len() == 1 => expr(args.remove(0), current_db),
                _ => Err(ParseError::new(format!("{name}(…) takes one command"), start)),
            }
        }
        Expr::Ident(name, pos) if name == "rs" => {
            let mut it = segs.into_iter();
            let (Some(Seg::Prop(m, mpos)), Some(Seg::Call(_, _)), None) = (it.next(), it.next(), it.next()) else {
                return Err(ParseError::new("Use rs.status() or rs.conf()", *pos));
            };
            let admin = "admin".to_string();
            match m.as_str() {
                "status" => Ok(fields(admin, doc! {"replSetGetStatus": 1})),
                "conf" | "config" => Ok(fields(admin, doc! {"replSetGetConfig": 1})),
                "hello" | "isMaster" => Ok(fields(admin, doc! {"hello": 1})),
                _ => Err(ParseError::new(format!("rs.{m}() is not supported; use db.adminCommand(…)"), mpos)),
            }
        }
        Expr::Ident(name, pos) if name == "sh" => {
            Err(ParseError::new("sh helpers are not supported; use db.adminCommand(…) (e.g. {listShards: 1})", *pos))
        }
        _ => Err(ParseError::new(
            "Commands start with `db.`, `show` or `use` (e.g. db.users.find({ age: { $gt: 30 } }))",
            start,
        )),
    }
}

fn fields(db: String, cmd: Document) -> Cmd {
    let write = command_writes(&cmd);
    Cmd::Command { db, cmd, show: Show::Fields, write }
}

type Segs = std::iter::Peekable<std::vec::IntoIter<Seg>>;

fn db_chain(mut db: String, segs: &mut Segs) -> PResult<Cmd> {
    loop {
        match segs.next() {
            None => return Ok(Cmd::Value(db)),
            Some(Seg::Prop(name, pos)) => {
                if matches!(segs.peek(), Some(Seg::Call(..))) {
                    let Some(Seg::Call(args, call_pos)) = segs.next() else { unreachable!() };
                    match name.as_str() {
                        "getCollection" => {
                            let coll = str_arg(&args, 0, call_pos, "getCollection")?;
                            return coll_chain(db, coll, segs, call_pos);
                        }
                        "getSiblingDB" | "getDB" => {
                            db = str_arg(&args, 0, call_pos, &name)?;
                            check_db_name(&db, args[0].pos())?;
                        }
                        "getMongo" => {
                            // db.getMongo().getDB('x')
                        }
                        _ => {
                            let cmd = db_method(db, &name, &args, pos, call_pos)?;
                            return finish_plain(cmd, segs);
                        }
                    }
                } else {
                    // A collection: `db.users`, `db.system.profile`.
                    let mut coll = name;
                    while matches!(segs.peek(), Some(Seg::Prop(..))) {
                        let mut ahead = segs.clone();
                        ahead.next();
                        if matches!(ahead.peek(), Some(Seg::Call(..))) {
                            break;
                        }
                        let Some(Seg::Prop(n, _)) = segs.next() else { unreachable!() };
                        coll.push('.');
                        coll.push_str(&n);
                    }
                    return coll_chain(db, coll, segs, pos);
                }
            }
            Some(Seg::Call(_, pos)) => return Err(ParseError::new("`db` is not a function", pos)),
            Some(Seg::Index(pos)) => {
                return Err(ParseError::new("Use db['name'] or db.getCollection('name') with a quoted name", pos));
            }
        }
    }
}

/// Allows harmless trailing `.toArray()` / `.pretty()`; anything else is an error.
fn finish_plain(cmd: Cmd, segs: &mut Segs) -> PResult<Cmd> {
    loop {
        match segs.next() {
            None => return Ok(cmd),
            Some(Seg::Prop(m, _)) if matches!(m.as_str(), "toArray" | "pretty") => {
                if let Some(Seg::Call(..)) = segs.peek() {
                    segs.next();
                }
            }
            Some(Seg::Prop(m, pos)) => {
                return Err(ParseError::new(format!("'.{m}' cannot follow this command"), pos));
            }
            Some(Seg::Call(_, pos)) | Some(Seg::Index(pos)) => {
                return Err(ParseError::new("Unexpected call", pos));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------------------------------------

fn arg(args: &[Expr], i: usize) -> PResult<Option<Bson>> {
    Ok(args.get(i).map(eval).transpose()?.filter(|b| !matches!(b, Bson::Undefined)))
}

fn doc_arg(args: &[Expr], i: usize, what: &str) -> PResult<Option<Document>> {
    match arg(args, i)? {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::Document(d)) => Ok(Some(d)),
        Some(_) => Err(ParseError::new(format!("{what} must be a document such as {{ field: value }}"), args[i].pos())),
    }
}

fn req_doc(args: &[Expr], i: usize, pos: usize, what: &str) -> PResult<Document> {
    match doc_arg(args, i, what)? {
        Some(d) => Ok(d),
        None => Err(ParseError::new(format!("{what} is required"), args.get(i).map(Expr::pos).unwrap_or(pos))),
    }
}

fn str_arg(args: &[Expr], i: usize, pos: usize, what: &str) -> PResult<String> {
    match arg(args, i)? {
        Some(Bson::String(s)) => Ok(s),
        Some(_) => Err(ParseError::new(format!("{what} expects a string"), args[i].pos())),
        None => Err(ParseError::new(format!("{what} expects a name"), pos)),
    }
}

fn int_arg(args: &[Expr], i: usize, what: &str) -> PResult<Option<i64>> {
    match arg(args, i)? {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::Int32(v)) => Ok(Some(v as i64)),
        Some(Bson::Int64(v)) => Ok(Some(v)),
        Some(Bson::Double(v)) if v.fract() == 0.0 => Ok(Some(v as i64)),
        Some(_) => Err(ParseError::new(format!("{what} expects an integer"), args[i].pos())),
    }
}

fn bool_arg(args: &[Expr], i: usize, default: bool) -> PResult<bool> {
    Ok(match arg(args, i)? {
        None | Some(Bson::Null) => default,
        Some(Bson::Boolean(b)) => b,
        Some(Bson::Int32(v)) => v != 0,
        Some(Bson::Int64(v)) => v != 0,
        Some(Bson::Double(v)) => v != 0.0,
        Some(_) => return Err(ParseError::new("Expected true or false", args[i].pos())),
    })
}

fn max_args(args: &[Expr], n: usize, name: &str, pos: usize) -> PResult<()> {
    if args.len() > n {
        return Err(ParseError::new(format!("{name} takes at most {n} argument(s)"), args[n].pos().max(pos)));
    }
    Ok(())
}

fn docs_of(v: Bson, pos: usize, what: &str) -> PResult<Vec<Document>> {
    match v {
        Bson::Array(items) => items
            .into_iter()
            .map(|b| match b {
                Bson::Document(d) => Ok(d),
                _ => Err(ParseError::new(format!("{what} must hold documents"), pos)),
            })
            .collect(),
        _ => Err(ParseError::new(format!("{what} must be an array of documents"), pos)),
    }
}

/// Copies the named options into a command document.
fn merge_opts(cmd: &mut Document, opts: &Document, keys: &[&str]) {
    for k in keys {
        if let Some(v) = opts.get(*k) {
            cmd.insert(*k, v.clone());
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Database methods
// ---------------------------------------------------------------------------------------------------------

fn db_method(db: String, name: &str, args: &[Expr], pos: usize, call_pos: usize) -> PResult<Cmd> {
    let admin = || "admin".to_string();
    Ok(match name {
        "getName" => Cmd::Value(db),
        "runCommand" | "adminCommand" => {
            let cmd = match arg(args, 0)? {
                Some(Bson::Document(d)) if !d.is_empty() => d,
                Some(Bson::String(s)) => doc! {s: 1},
                _ => return Err(ParseError::new(format!("{name} expects a command document"), call_pos)),
            };
            let db = if name == "adminCommand" { admin() } else { db };
            run_command(db, cmd)
        }
        "stats" => {
            let mut cmd = doc! {"dbStats": 1};
            if let Some(scale) = int_arg(args, 0, "scale").ok().flatten() {
                cmd.insert("scale", scale);
            } else if let Some(opts) = doc_arg(args, 0, "options").ok().flatten() {
                merge_opts(&mut cmd, &opts, &["scale", "freeStorage"]);
            }
            fields(db, cmd)
        }
        "serverStatus" => fields(admin(), doc! {"serverStatus": 1}),
        "hostInfo" => fields(admin(), doc! {"hostInfo": 1}),
        "version" => {
            Cmd::Command { db: admin(), cmd: doc! {"buildInfo": 1}, show: Show::Value("version"), write: false }
        }
        "hello" | "isMaster" => fields(db, doc! {"hello": 1}),
        "getProfilingStatus" => fields(db, doc! {"profile": -1}),
        "getCollectionNames" => Cmd::ShowCollections { db },
        "getCollectionInfos" => {
            let mut cmd = doc! {"listCollections": 1};
            if let Some(f) = doc_arg(args, 0, "filter")? {
                cmd.insert("filter", f);
            }
            Cmd::Cursor { db, cmd, limit: Limit::None, write: false }
        }
        "createCollection" => {
            let coll = str_arg(args, 0, call_pos, "createCollection")?;
            let mut cmd = doc! {"create": &coll};
            if let Some(opts) = doc_arg(args, 1, "options")? {
                cmd.extend(opts);
            }
            Cmd::Command { db, cmd, show: Show::Message(format!("Created collection {coll}")), write: true }
        }
        "createView" => {
            let view = str_arg(args, 0, call_pos, "createView")?;
            let source = str_arg(args, 1, call_pos, "createView source")?;
            let pipeline = match arg(args, 2)? {
                Some(v @ Bson::Array(_)) => v,
                None => Bson::Array(vec![]),
                Some(_) => return Err(ParseError::new("The pipeline must be an array", args[2].pos())),
            };
            let mut cmd = doc! {"create": &view, "viewOn": source, "pipeline": pipeline};
            if let Some(opts) = doc_arg(args, 3, "options")? {
                cmd.extend(opts);
            }
            Cmd::Command { db, cmd, show: Show::Message(format!("Created view {view}")), write: true }
        }
        "dropDatabase" => Cmd::Command {
            show: Show::Message(format!("Dropped database {db}")),
            db,
            cmd: doc! {"dropDatabase": 1},
            write: true,
        },
        "currentOp" => {
            let mut cmd = doc! {"currentOp": 1};
            if let Some(Bson::Boolean(true)) = arg(args, 0)? {
                cmd.insert("$all", true);
            } else if let Some(f) = doc_arg(args, 0, "filter").ok().flatten() {
                cmd.extend(f);
            }
            Cmd::Command { db: admin(), cmd, show: Show::Array("inprog"), write: false }
        }
        "killOp" => {
            let op = arg(args, 0)?.ok_or_else(|| ParseError::new("killOp expects an operation id", call_pos))?;
            Cmd::Command { db: admin(), cmd: doc! {"killOp": 1, "op": op}, show: Show::Fields, write: true }
        }
        "getUsers" => Cmd::Command { db, cmd: doc! {"usersInfo": 1}, show: Show::Array("users"), write: false },
        "getRoles" => Cmd::Command { db, cmd: doc! {"rolesInfo": 1}, show: Show::Array("roles"), write: false },
        "aggregate" => {
            let (pipeline, opts) = pipeline_args(args, call_pos)?;
            aggregate_cmd(db, Bson::Int32(1), pipeline, opts)
        }
        "getCollection" | "getSiblingDB" => unreachable!(),
        "watch" => return Err(ParseError::new("Change streams are not supported", pos)),
        _ => {
            return Err(ParseError::new(
                format!(
                    "Unsupported database method 'db.{name}()' (to use a collection with this name, write db.getCollection('{name}'))"
                ),
                pos,
            ));
        }
    })
}

/// `db.runCommand(...)`: cursor commands stream their documents.
fn run_command(db: String, mut cmd: Document) -> Cmd {
    let first = cmd.keys().next().cloned().unwrap_or_default();
    let write = command_writes(&cmd);
    match first.as_str() {
        "find" | "listCollections" | "listIndexes" => {
            Cmd::Cursor { db, limit: if first == "find" { Limit::Find } else { Limit::None }, cmd, write }
        }
        "aggregate" if !cmd.get_bool("explain").unwrap_or(false) => {
            if !cmd.contains_key("cursor") {
                cmd.insert("cursor", Document::new());
            }
            Cmd::Cursor { db, cmd, limit: if write { Limit::None } else { Limit::Pipeline }, write }
        }
        _ => Cmd::Command { db, cmd, show: Show::Fields, write },
    }
}

/// `aggregate([stages], options)` or the old `aggregate(stage, stage, …)`.
fn pipeline_args(args: &[Expr], call_pos: usize) -> PResult<(Vec<Bson>, Document)> {
    match arg(args, 0)? {
        Some(Bson::Array(stages)) => {
            for s in &stages {
                if !matches!(s, Bson::Document(_)) {
                    return Err(ParseError::new("Pipeline stages must be documents", args[0].pos()));
                }
            }
            Ok((stages, doc_arg(args, 1, "options")?.unwrap_or_default()))
        }
        None => Ok((Vec::new(), Document::new())),
        Some(Bson::Document(_)) => {
            let mut stages = Vec::new();
            for (i, a) in args.iter().enumerate() {
                match eval(a)? {
                    Bson::Document(d) => stages.push(Bson::Document(d)),
                    _ => return Err(ParseError::new("Pipeline stages must be documents", args[i].pos())),
                }
            }
            Ok((stages, Document::new()))
        }
        Some(_) => Err(ParseError::new("aggregate expects an array of stages", call_pos)),
    }
}

fn aggregate_cmd(db: String, target: Bson, pipeline: Vec<Bson>, opts: Document) -> Cmd {
    let write = pipeline_writes(&pipeline);
    let mut cmd = doc! {"aggregate": target, "pipeline": pipeline};
    let mut cursor = Document::new();
    if let Some(bs) = opts.get("batchSize") {
        cursor.insert("batchSize", bs.clone());
    }
    cmd.insert("cursor", cursor);
    merge_opts(
        &mut cmd,
        &opts,
        &[
            "allowDiskUse",
            "maxTimeMS",
            "collation",
            "hint",
            "comment",
            "let",
            "bypassDocumentValidation",
            "readConcern",
            "writeConcern",
        ],
    );
    Cmd::Cursor { db, cmd, limit: if write { Limit::None } else { Limit::Pipeline }, write }
}

// ---------------------------------------------------------------------------------------------------------
// Collection methods
// ---------------------------------------------------------------------------------------------------------

fn coll_chain(db: String, coll: String, segs: &mut Segs, pos: usize) -> PResult<Cmd> {
    if coll.is_empty() {
        return Err(ParseError::new("Collection names cannot be empty", pos));
    }
    let (name, mpos) = match segs.next() {
        Some(Seg::Prop(m, p)) => (m, p),
        None => {
            return Err(ParseError::new(
                format!("Add a method to the collection, e.g. db.getCollection('{coll}').find({{}})"),
                pos,
            ));
        }
        Some(Seg::Call(_, p)) | Some(Seg::Index(p)) => {
            return Err(ParseError::new("A collection is not a function; add a method such as .find()", p));
        }
    };
    let Some(Seg::Call(args, call_pos)) = segs.next() else {
        return Err(ParseError::new(format!("'{name}' must be called: .{name}(…)"), mpos));
    };
    if name == "explain" {
        let verbosity = verbosity(&args)?;
        let inner = coll_chain(db, coll, segs, pos)?;
        return explain(inner, verbosity, mpos);
    }
    let cmd = coll_method(&db, &coll, &name, &args, mpos, call_pos, segs)?;
    finish_plain(cmd, segs)
}

fn verbosity(args: &[Expr]) -> PResult<String> {
    Ok(match arg(args, 0)? {
        None | Some(Bson::Null) => "queryPlanner".into(),
        Some(Bson::Boolean(true)) => "allPlansExecution".into(),
        Some(Bson::Boolean(false)) => "queryPlanner".into(),
        Some(Bson::String(s)) => s,
        Some(_) => return Err(ParseError::new("explain expects a verbosity such as 'executionStats'", args[0].pos())),
    })
}

fn explain(inner: Cmd, verbosity: String, pos: usize) -> PResult<Cmd> {
    let (db, cmd) = match inner {
        Cmd::Cursor { db, cmd, .. } => (db, cmd),
        Cmd::Count { db, how: CountHow::Command(cmd) | CountHow::Pipeline(cmd) } => (db, cmd),
        Cmd::Command { db, cmd, .. } if cmd.contains_key("distinct") || cmd.contains_key("findAndModify") => (db, cmd),
        Cmd::Update { db, coll, filter, update, many, opts, .. } => {
            let mut u = doc! {"q": filter, "u": update, "multi": many};
            merge_opts(&mut u, &opts, &["upsert", "arrayFilters", "hint", "collation"]);
            (db, doc! {"update": coll, "updates": [u]})
        }
        Cmd::Delete { db, coll, filter, many, .. } => {
            (db, doc! {"delete": coll, "deletes": [{"q": filter, "limit": if many { 0 } else { 1 }}]})
        }
        _ => {
            return Err(ParseError::new(
                "explain() applies to find, aggregate, count, distinct, update and delete",
                pos,
            ));
        }
    };
    Ok(Cmd::Command { db, cmd: doc! {"explain": cmd, "verbosity": verbosity}, show: Show::Fields, write: false })
}

/// Index name the server would give `keys`: `a_1_b_-1`.
pub fn index_name(keys: &Document) -> String {
    let mut parts = Vec::new();
    for (k, v) in keys {
        let v = match v {
            Bson::Int32(i) => i.to_string(),
            Bson::Int64(i) => i.to_string(),
            Bson::Double(f) if f.fract() == 0.0 => (*f as i64).to_string(),
            Bson::Double(f) => f.to_string(),
            Bson::String(s) => s.clone(),
            other => other.to_string(),
        };
        parts.push(format!("{k}_{v}"));
    }
    parts.join("_")
}

fn check_update(update: &Bson, pos: usize) -> PResult<()> {
    match update {
        Bson::Document(d) => {
            if d.is_empty() {
                return Err(ParseError::new("The update document is empty", pos));
            }
            if let Some(k) = d.keys().find(|k| !k.starts_with('$')) {
                return Err(ParseError::new(
                    format!(
                        "Update documents need operators such as {{ $set: {{ {k}: … }} }}; use replaceOne to replace a whole document"
                    ),
                    pos,
                ));
            }
            Ok(())
        }
        Bson::Array(stages) if stages.iter().all(|s| matches!(s, Bson::Document(_))) => Ok(()),
        _ => Err(ParseError::new("The update must be a document of operators or an aggregation pipeline", pos)),
    }
}

fn check_replacement(d: &Document, pos: usize) -> PResult<()> {
    if let Some(k) = d.keys().find(|k| k.starts_with('$')) {
        return Err(ParseError::new(
            format!("Replacement documents cannot contain operators ({k}); use updateOne"),
            pos,
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn coll_method(
    db: &str,
    coll: &str,
    name: &str,
    args: &[Expr],
    mpos: usize,
    call_pos: usize,
    segs: &mut Segs,
) -> PResult<Cmd> {
    let db = db.to_string();
    let coll_s = coll.to_string();
    let arg_pos = |i: usize| args.get(i).map(Expr::pos).unwrap_or(call_pos);
    Ok(match name {
        "find" | "findOne" => {
            max_args(args, 3, name, call_pos)?;
            let mut cmd = doc! {"find": coll, "filter": doc_arg(args, 0, "The filter")?.unwrap_or_default()};
            if let Some(p) = doc_arg(args, 1, "The projection")? {
                cmd.insert("projection", p);
            }
            if let Some(opts) = doc_arg(args, 2, "options")? {
                merge_opts(
                    &mut cmd,
                    &opts,
                    &[
                        "sort",
                        "limit",
                        "skip",
                        "hint",
                        "collation",
                        "maxTimeMS",
                        "comment",
                        "batchSize",
                        "allowDiskUse",
                        "min",
                        "max",
                        "returnKey",
                        "showRecordId",
                        "let",
                    ],
                );
                if let Some(p) = opts.get("projection") {
                    cmd.insert("projection", p.clone());
                }
            }
            if name == "findOne" {
                cmd.insert("limit", 1);
                cmd.insert("singleBatch", true);
            }
            return find_chain(db, cmd, segs, name == "findOne");
        }
        "aggregate" => {
            let (pipeline, opts) = pipeline_args(args, call_pos)?;
            let explain_opt = opts.get_bool("explain").unwrap_or(false);
            let cmd = aggregate_cmd(db, Bson::String(coll_s), pipeline, opts);
            let cmd = if explain_opt { explain(cmd, "queryPlanner".into(), mpos)? } else { cmd };
            return aggregate_chain(cmd, segs);
        }
        "countDocuments" => {
            let filter = doc_arg(args, 0, "The filter")?.unwrap_or_default();
            let opts = doc_arg(args, 1, "options")?.unwrap_or_default();
            let mut pipeline = vec![Bson::Document(doc! {"$match": filter})];
            if let Some(s) = opts.get("skip") {
                pipeline.push(Bson::Document(doc! {"$skip": s.clone()}));
            }
            if let Some(l) = opts.get("limit") {
                pipeline.push(Bson::Document(doc! {"$limit": l.clone()}));
            }
            pipeline.push(Bson::Document(doc! {"$group": {"_id": 1, "n": {"$sum": 1}}}));
            let mut cmd = doc! {"aggregate": coll, "pipeline": pipeline, "cursor": {}};
            merge_opts(&mut cmd, &opts, &["hint", "maxTimeMS", "collation", "comment"]);
            Cmd::Count { db, how: CountHow::Pipeline(cmd) }
        }
        "estimatedDocumentCount" => {
            let mut cmd = doc! {"count": coll};
            if let Some(opts) = doc_arg(args, 0, "options")? {
                merge_opts(&mut cmd, &opts, &["maxTimeMS", "comment"]);
            }
            Cmd::Count { db, how: CountHow::Command(cmd) }
        }
        "count" => {
            let mut cmd = doc! {"count": coll};
            if let Some(f) = doc_arg(args, 0, "The filter")? {
                cmd.insert("query", f);
            }
            if let Some(opts) = doc_arg(args, 1, "options")? {
                merge_opts(&mut cmd, &opts, &["limit", "skip", "hint", "maxTimeMS", "collation", "comment"]);
            }
            Cmd::Count { db, how: CountHow::Command(cmd) }
        }
        "distinct" => {
            let key = str_arg(args, 0, call_pos, "distinct")?;
            let mut cmd = doc! {"distinct": coll, "key": key};
            if let Some(f) = doc_arg(args, 1, "The filter")? {
                cmd.insert("query", f);
            }
            if let Some(opts) = doc_arg(args, 2, "options")? {
                merge_opts(&mut cmd, &opts, &["collation", "maxTimeMS", "comment", "hint"]);
            }
            Cmd::Command { db, cmd, show: Show::Values("values"), write: false }
        }
        "insertOne" | "insertMany" | "insert" | "save" => {
            let v = arg(args, 0)?.ok_or_else(|| ParseError::new(format!("{name} expects a document"), call_pos))?;
            let opts = doc_arg(args, 1, "options")?.unwrap_or_default();
            let (docs, many) = match (name, v) {
                ("insertMany", v) | ("insert", v @ Bson::Array(_)) => {
                    (docs_of(v, arg_pos(0), "insertMany's argument")?, true)
                }
                (_, Bson::Document(d)) => (vec![d], false),
                _ => return Err(ParseError::new(format!("{name} expects a document"), arg_pos(0))),
            };
            for d in &docs {
                check_replacement(d, arg_pos(0))?;
            }
            if docs.is_empty() {
                return Err(ParseError::new("insertMany needs at least one document", arg_pos(0)));
            }
            Cmd::Insert { db, coll: coll_s, docs, many, opts }
        }
        "updateOne" | "updateMany" | "update" => {
            let filter = req_doc(args, 0, call_pos, "The filter")?;
            let update = arg(args, 1)?.ok_or_else(|| ParseError::new(format!("{name} expects an update"), call_pos))?;
            check_update(&update, arg_pos(1))?;
            let opts = doc_arg(args, 2, "options")?.unwrap_or_default();
            let many = name == "updateMany" || (name == "update" && opts.get_bool("multi").unwrap_or(false));
            Cmd::Update { db, coll: coll_s, filter, update, many, replace: false, opts }
        }
        "replaceOne" => {
            let filter = req_doc(args, 0, call_pos, "The filter")?;
            let replacement = req_doc(args, 1, call_pos, "The replacement")?;
            check_replacement(&replacement, arg_pos(1))?;
            let opts = doc_arg(args, 2, "options")?.unwrap_or_default();
            Cmd::Update {
                db,
                coll: coll_s,
                filter,
                update: Bson::Document(replacement),
                many: false,
                replace: true,
                opts,
            }
        }
        "deleteOne" | "deleteMany" | "remove" => {
            let filter = req_doc(args, 0, call_pos, "The filter")?;
            let (many, opts) = match arg(args, 1)? {
                Some(Bson::Boolean(just_one)) if name == "remove" => (!just_one, Document::new()),
                _ => {
                    let opts = doc_arg(args, 1, "options")?.unwrap_or_default();
                    let many = name == "deleteMany" || (name == "remove" && !opts.get_bool("justOne").unwrap_or(false));
                    (many, opts)
                }
            };
            Cmd::Delete { db, coll: coll_s, filter, many, opts }
        }
        "findOneAndUpdate" | "findOneAndReplace" | "findOneAndDelete" => {
            let filter = req_doc(args, 0, call_pos, "The filter")?;
            let mut cmd = doc! {"findAndModify": coll, "query": filter};
            let opts_at = if name == "findOneAndDelete" { 1 } else { 2 };
            if name == "findOneAndDelete" {
                cmd.insert("remove", true);
            } else {
                let update =
                    arg(args, 1)?.ok_or_else(|| ParseError::new(format!("{name} expects an update"), call_pos))?;
                if name == "findOneAndUpdate" {
                    check_update(&update, arg_pos(1))?;
                } else {
                    match &update {
                        Bson::Document(d) => check_replacement(d, arg_pos(1))?,
                        _ => return Err(ParseError::new("The replacement must be a document", arg_pos(1))),
                    }
                }
                cmd.insert("update", update);
            }
            let opts = doc_arg(args, opts_at, "options")?.unwrap_or_default();
            if opts.get_str("returnDocument") == Ok("after") || opts.get_bool("returnNewDocument").unwrap_or(false) {
                cmd.insert("new", true);
            }
            if let Some(p) = opts.get("projection") {
                cmd.insert("fields", p.clone());
            }
            merge_opts(
                &mut cmd,
                &opts,
                &["sort", "upsert", "arrayFilters", "hint", "collation", "maxTimeMS", "comment", "let"],
            );
            Cmd::Command { db, cmd, show: Show::Modified, write: true }
        }
        "createIndex" | "ensureIndex" | "createIndexes" => {
            let opts = doc_arg(args, 1, "options")?.unwrap_or_default();
            let keys_list: Vec<Document> = if name == "createIndexes" {
                docs_of(arg(args, 0)?.unwrap_or(Bson::Array(vec![])), arg_pos(0), "createIndexes' argument")?
            } else {
                vec![req_doc(args, 0, call_pos, "The index keys")?]
            };
            if keys_list.is_empty() {
                return Err(ParseError::new("No index keys given", arg_pos(0)));
            }
            let mut names = Vec::new();
            let mut indexes = Vec::new();
            for keys in keys_list {
                if keys.is_empty() {
                    return Err(ParseError::new("Index keys cannot be empty", arg_pos(0)));
                }
                let iname = match opts.get_str("name") {
                    Ok(n) if name != "createIndexes" => n.to_string(),
                    _ => index_name(&keys),
                };
                let mut spec = doc! {"key": keys, "name": &iname};
                for (k, v) in &opts {
                    if k != "name" {
                        spec.insert(k.clone(), v.clone());
                    }
                }
                names.push(iname);
                indexes.push(Bson::Document(spec));
            }
            Cmd::Command {
                db,
                cmd: doc! {"createIndexes": coll, "indexes": indexes},
                show: Show::Indexes(names),
                write: true,
            }
        }
        "dropIndex" | "dropIndexes" => {
            let index = match arg(args, 0)? {
                None if name == "dropIndexes" => Bson::String("*".into()),
                None => return Err(ParseError::new("dropIndex expects an index name or key document", call_pos)),
                Some(Bson::String(s)) if s == "*" && name == "dropIndex" => {
                    return Err(ParseError::new("Use dropIndexes() to drop every index", arg_pos(0)));
                }
                Some(v @ (Bson::String(_) | Bson::Document(_) | Bson::Array(_))) => v,
                Some(_) => return Err(ParseError::new("Expected an index name or key document", arg_pos(0))),
            };
            let what = match &index {
                Bson::String(s) if s == "*" => "Dropped all indexes except _id_".to_string(),
                Bson::String(s) => format!("Dropped index {s}"),
                other => format!("Dropped index {}", crate::render::bson_json(other)),
            };
            Cmd::Command { db, cmd: doc! {"dropIndexes": coll, "index": index}, show: Show::Message(what), write: true }
        }
        "getIndexes" | "getIndexSpecs" | "getIndices" | "getIndexKeys" => {
            Cmd::Cursor { db, cmd: doc! {"listIndexes": coll}, limit: Limit::None, write: false }
        }
        "drop" => Cmd::Command { db, cmd: doc! {"drop": coll}, show: Show::Drop(coll_s), write: true },
        "stats" => {
            let mut cmd = doc! {"collStats": coll};
            if let Some(scale) = int_arg(args, 0, "scale").ok().flatten() {
                cmd.insert("scale", scale);
            } else if let Some(opts) = doc_arg(args, 0, "options").ok().flatten() {
                merge_opts(&mut cmd, &opts, &["scale"]);
            }
            Cmd::Command { db, cmd, show: Show::Fields, write: false }
        }
        "dataSize" | "storageSize" | "totalIndexSize" => {
            let field = match name {
                "dataSize" => "size",
                "storageSize" => "storageSize",
                _ => "totalIndexSize",
            };
            Cmd::Command { db, cmd: doc! {"collStats": coll}, show: Show::Value(field), write: false }
        }
        "latencyStats" => Cmd::Cursor {
            db,
            cmd: doc! {"aggregate": coll, "pipeline": [{"$collStats": {"latencyStats": {"histograms": bool_arg(args, 0, false).unwrap_or(false)}}}], "cursor": {}},
            limit: Limit::None,
            write: false,
        },
        "renameCollection" => {
            let to = str_arg(args, 0, call_pos, "renameCollection")?;
            let drop_target = bool_arg(args, 1, false)?;
            Cmd::Command {
                show: Show::Message(format!("Renamed {coll} to {to}")),
                cmd: doc! {"renameCollection": format!("{db}.{coll}"), "to": format!("{db}.{to}"), "dropTarget": drop_target},
                db: "admin".into(),
                write: true,
            }
        }
        "validate" => {
            let mut cmd = doc! {"validate": coll};
            match arg(args, 0)? {
                Some(Bson::Boolean(full)) => {
                    cmd.insert("full", full);
                }
                Some(Bson::Document(opts)) => cmd.extend(opts),
                _ => {}
            }
            Cmd::Command { db, cmd, show: Show::Fields, write: false }
        }
        "hideIndex" | "unhideIndex" => {
            let index =
                arg(args, 0)?.ok_or_else(|| ParseError::new(format!("{name} expects an index name"), call_pos))?;
            let key = if matches!(index, Bson::String(_)) { "name" } else { "keyPattern" };
            Cmd::Command {
                cmd: doc! {"collMod": coll, "index": {key: index, "hidden": name == "hideIndex"}},
                db,
                show: Show::Fields,
                write: true,
            }
        }
        "getName" => Cmd::Value(coll_s),
        "getFullName" => Cmd::Value(format!("{db}.{coll}")),
        "watch" => return Err(ParseError::new("Change streams are not supported", mpos)),
        "bulkWrite" => {
            return Err(ParseError::new("bulkWrite is not supported; use insertMany, updateMany or deleteMany", mpos));
        }
        "mapReduce" | "forEach" | "map" => return Err(ParseError::new("JavaScript functions are not supported", mpos)),
        _ => return Err(ParseError::new(format!("Unsupported collection method '{name}'"), mpos)),
    })
}

fn find_chain(db: String, mut cmd: Document, segs: &mut Segs, single: bool) -> PResult<Cmd> {
    loop {
        let (m, mpos) = match segs.next() {
            None => return Ok(Cmd::Cursor { db, cmd, limit: Limit::Find, write: false }),
            Some(Seg::Prop(m, p)) => (m, p),
            Some(Seg::Call(_, p)) | Some(Seg::Index(p)) => return Err(ParseError::new("Unexpected call", p)),
        };
        let args = match segs.next() {
            Some(Seg::Call(args, _)) => args,
            _ => return Err(ParseError::new(format!("'{m}' must be called: .{m}(…)"), mpos)),
        };
        if single && !matches!(m.as_str(), "toArray" | "pretty") {
            return Err(ParseError::new(format!("findOne() returns a document; '.{m}()' cannot follow it"), mpos));
        }
        let int = |what: &str| -> PResult<i64> {
            int_arg(&args, 0, what)?.ok_or_else(|| ParseError::new(format!("{what} expects a number"), mpos))
        };
        match m.as_str() {
            "sort" => {
                cmd.insert("sort", req_doc(&args, 0, mpos, "The sort")?);
            }
            "limit" => {
                let n = int("limit")?;
                if n == 0 {
                    cmd.remove("limit");
                } else {
                    cmd.insert("limit", n.abs());
                    if n < 0 {
                        cmd.insert("singleBatch", true);
                    }
                }
            }
            "skip" => {
                cmd.insert("skip", int("skip")?);
            }
            "projection" | "project" => {
                cmd.insert("projection", req_doc(&args, 0, mpos, "The projection")?);
            }
            "batchSize" => {
                cmd.insert("batchSize", int("batchSize")?);
            }
            "maxTimeMS" => {
                cmd.insert("maxTimeMS", int("maxTimeMS")?);
            }
            "hint" => {
                let h = arg(&args, 0)?.ok_or_else(|| ParseError::new("hint expects an index", mpos))?;
                cmd.insert("hint", h);
            }
            "collation" => {
                cmd.insert("collation", req_doc(&args, 0, mpos, "The collation")?);
            }
            "comment" => {
                cmd.insert("comment", arg(&args, 0)?.unwrap_or(Bson::Null));
            }
            "allowDiskUse" => {
                cmd.insert("allowDiskUse", bool_arg(&args, 0, true)?);
            }
            "min" | "max" => {
                cmd.insert(m.as_str(), req_doc(&args, 0, mpos, &m)?);
            }
            "returnKey" | "showRecordId" => {
                cmd.insert(m.as_str(), bool_arg(&args, 0, true)?);
            }
            "noCursorTimeout" => {
                cmd.insert("noCursorTimeout", true);
            }
            "readPref" | "readConcern" | "maxAwaitTimeMS" | "toArray" | "pretty" => {}
            "count" | "size" | "itcount" => {
                let apply = m != "count" || bool_arg(&args, 0, false)?;
                let coll = cmd.get_str("find").unwrap_or_default().to_string();
                let mut c = doc! {"count": coll};
                if let Ok(f) = cmd.get_document("filter")
                    && !f.is_empty()
                {
                    c.insert("query", f.clone());
                }
                let keys: &[&str] = if apply {
                    &["limit", "skip", "hint", "collation", "maxTimeMS"]
                } else {
                    &["hint", "collation", "maxTimeMS"]
                };
                merge_opts(&mut c, &cmd, keys);
                return finish_plain(Cmd::Count { db, how: CountHow::Command(c) }, segs);
            }
            "explain" => {
                let v = verbosity(&args)?;
                let inner = Cmd::Cursor { db, cmd, limit: Limit::Find, write: false };
                return finish_plain(explain(inner, v, mpos)?, segs);
            }
            "forEach" | "map" => return Err(ParseError::new("JavaScript functions are not supported", mpos)),
            "tailable" | "addOption" => return Err(ParseError::new(format!("'{m}' is not supported"), mpos)),
            "hasNext" | "next" => {
                return Err(ParseError::new("Cursors are shown in full; use .limit(1) or findOne()", mpos));
            }
            _ => return Err(ParseError::new(format!("Unsupported cursor method '{m}'"), mpos)),
        }
    }
}

fn aggregate_chain(cmd: Cmd, segs: &mut Segs) -> PResult<Cmd> {
    loop {
        match segs.next() {
            None => return Ok(cmd),
            Some(Seg::Prop(m, mpos)) => {
                let args = match segs.next() {
                    Some(Seg::Call(args, _)) => args,
                    _ => return Err(ParseError::new(format!("'{m}' must be called: .{m}(…)"), mpos)),
                };
                match m.as_str() {
                    "toArray" | "pretty" => {}
                    "explain" => {
                        let v = verbosity(&args)?;
                        return finish_plain(explain(cmd, v, mpos)?, segs);
                    }
                    _ => return Err(ParseError::new(format!("'.{m}()' cannot follow aggregate()"), mpos)),
                }
            }
            Some(Seg::Call(_, p)) | Some(Seg::Index(p)) => return Err(ParseError::new("Unexpected call", p)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse_statement;

    fn pc(s: &str) -> Cmd {
        interpret(parse_statement(s).unwrap_or_else(|e| panic!("{s}: {e}")), "test")
            .unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    fn err(s: &str) -> String {
        match parse_statement(s) {
            Err(e) => e.message,
            Ok(st) => interpret(st, "test").expect_err(s).message,
        }
    }

    #[test]
    fn read_commands_are_sorted() {
        let mut v = READ_COMMANDS.to_vec();
        v.sort();
        assert_eq!(v, READ_COMMANDS);
    }

    #[test]
    fn find_chains() {
        let Cmd::Cursor { db, cmd, limit, write } =
            pc("db.users.find({age: {$gt: 30}}, {name: 1}).sort({age: -1}).skip(5).limit(10)")
        else {
            panic!()
        };
        assert_eq!(db, "test");
        assert_eq!(limit, Limit::Find);
        assert!(!write);
        assert_eq!(
            cmd,
            doc! {"find": "users", "filter": {"age": {"$gt": 30}}, "projection": {"name": 1}, "sort": {"age": -1}, "skip": 5i64, "limit": 10i64}
        );
        let Cmd::Cursor { cmd, .. } = pc("db.getCollection('my coll').findOne({_id: 1})") else { panic!() };
        assert_eq!(cmd, doc! {"find": "my coll", "filter": {"_id": 1}, "limit": 1, "singleBatch": true});
        let Cmd::Cursor { cmd, .. } = pc("db['a-b'].find()") else { panic!() };
        assert_eq!(cmd.get_str("find").unwrap(), "a-b");
        let Cmd::Cursor { cmd, db, .. } = pc("db.getSiblingDB('other').system.profile.find()") else { panic!() };
        assert_eq!(db, "other");
        assert_eq!(cmd.get_str("find").unwrap(), "system.profile");
        let Cmd::Count { how: CountHow::Command(c), .. } = pc("db.users.find({a: 1}).count()") else { panic!() };
        assert_eq!(c, doc! {"count": "users", "query": {"a": 1}});
        let Cmd::Command { cmd, .. } = pc("db.users.find({}).explain('executionStats')") else { panic!() };
        assert_eq!(cmd.get_str("verbosity").unwrap(), "executionStats");
    }

    #[test]
    fn aggregate_and_counts() {
        let Cmd::Cursor { cmd, limit, write, .. } =
            pc("db.orders.aggregate([{$match: {}}, {$group: {_id: '$x', n: {$sum: 1}}}])")
        else {
            panic!()
        };
        assert_eq!(limit, Limit::Pipeline);
        assert!(!write);
        assert!(cmd.contains_key("cursor"));
        let Cmd::Cursor { write, limit, .. } = pc("db.orders.aggregate([{$out: 'x'}])") else { panic!() };
        assert!(write);
        assert_eq!(limit, Limit::None);
        assert!(matches!(pc("db.c.countDocuments({a: 1})"), Cmd::Count { how: CountHow::Pipeline(_), .. }));
        assert!(matches!(pc("db.c.estimatedDocumentCount()"), Cmd::Count { how: CountHow::Command(_), .. }));
        assert!(matches!(pc("db.c.distinct('x', {})"), Cmd::Command { show: Show::Values("values"), .. }));
    }

    #[test]
    fn writes() {
        let Cmd::Insert { docs, many, .. } = pc("db.c.insertMany([{a: 1}, {a: 2}])") else { panic!() };
        assert_eq!(docs.len(), 2);
        assert!(many);
        let Cmd::Update { many, replace, .. } = pc("db.c.updateMany({}, {$set: {a: 1}}, {upsert: true})") else {
            panic!()
        };
        assert!(many && !replace);
        assert!(err("db.c.updateOne({}, {a: 1})").contains("$set"));
        assert!(err("db.c.replaceOne({}, {$set: {a: 1}})").contains("operators"));
        let Cmd::Delete { many, .. } = pc("db.c.deleteOne({a: 1})") else { panic!() };
        assert!(!many);
        let Cmd::Command { cmd: c, show: Show::Indexes(names), write, .. } =
            pc("db.c.createIndex({a: 1, b: -1}, {unique: true})")
        else {
            panic!()
        };
        assert!(write);
        assert_eq!(names, ["a_1_b_-1"]);
        assert!(c.get_array("indexes").unwrap()[0].as_document().unwrap().get_bool("unique").unwrap());
        assert!(pc("db.c.drop()").writes());
        assert!(pc("db.runCommand({drop: 'x'})").writes());
        assert!(!pc("db.runCommand({ping: 1})").writes());
        assert!(!pc("db.runCommand('ping')").writes());
        assert!(pc("db.c.findOneAndUpdate({a: 1}, {$inc: {n: 1}}, {returnDocument: 'after'})").writes());
    }

    #[test]
    fn db_level() {
        assert_eq!(pc("db"), Cmd::Value("test".into()));
        assert_eq!(pc("db.getName()"), Cmd::Value("test".into()));
        assert_eq!(pc("show dbs"), Cmd::ShowDbs);
        assert_eq!(pc("use shop"), Cmd::Use("shop".into()));
        assert!(matches!(pc("db.stats()"), Cmd::Command { show: Show::Fields, .. }));
        assert!(matches!(pc("db.runCommand({find: 'x', filter: {}})"), Cmd::Cursor { .. }));
        assert!(err("db.users").contains("Add a method"));
        assert!(err("db.users.find().forEach(d => d)").contains("functions"));
        assert!(err("foo.bar()").contains("start with"));
        assert!(err("db.c.find().frobnicate()").contains("Unsupported cursor method"));
        assert!(matches!(pc("printjson(db.c.findOne())"), Cmd::Cursor { .. }));
    }
}
