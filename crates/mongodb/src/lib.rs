//! sag-mongodb: MongoDB for Sagittarion.
//!
//! Statements are a mongosh subset parsed in Rust ([`parse`], [`shell`]); results stream from the
//! server's cursor straight into columnar rows ([`render`]). TLS is rustls only.

mod conn;
mod edit;
mod exec;
mod meta;
pub mod parse;
pub mod render;
pub mod shell;
mod tls;

use std::sync::Arc;
use std::time::Instant;

use anyhow::anyhow;
use async_trait::async_trait;
use mongodb::Client;
use mongodb::bson::{Document, doc};
use parking_lot::Mutex;
use sag_core::{
    BrowseInfo, BrowseRequest, Capabilities, Catalog, Change, ConnectionConfig, DbError, DbKind, Dialect, Driver,
    ExecContext, ListRequest, NetTarget, ObjectKind, ObjectRef, ObjectSummary, ServerInfo, TableDetails, TableRef,
};

pub use parse::{parse_document, parse_statement, parse_value};

pub struct MongoDriver {
    client: Client,
    _forwarder: Option<conn::Forwarder>,
    current_db: Mutex<String>,
    /// The database the connection was configured with (or `test`).
    default_db: String,
    read_only: bool,
    /// Multi-document transactions work (replica set or sharded cluster).
    transactions: bool,
    version: String,
    label: String,
    details: Vec<(String, String)>,
}

/// The driver's server selection error without the topology dump: `Cannot reach h:1: <error>`.
fn selection_message(message: &str) -> String {
    let mut out = Vec::new();
    let mut rest = message;
    while let Some(i) = rest.find("Address: ") {
        rest = &rest[i + 9..];
        let addr = rest.split(',').next().unwrap_or("").trim();
        let err = rest.find("Error: ").filter(|e| rest[..*e].find("Address: ").is_none()).map(|e| {
            let t = &rest[e + 7..];
            let t = t.strip_prefix("Kind: ").unwrap_or(t);
            t.split(", labels:").next().unwrap_or(t).trim().to_string()
        });
        if let Some(err) = err {
            out.push(format!("{addr}: {err}"));
        }
    }
    if out.is_empty() {
        format!("Cannot reach the server: {}", message.lines().next().unwrap_or(message))
    } else {
        format!("Cannot reach {}", out.join("; "))
    }
}

/// A failed server check as one readable line.
fn check_failure(addr: &str, e: &mongodb::error::Error, tls_on: bool) -> String {
    use mongodb::error::ErrorKind;
    let what = match e.kind.as_ref() {
        ErrorKind::Io(io) => io.to_string(),
        ErrorKind::Authentication { message, .. } => format!("authentication failed: {message}"),
        ErrorKind::Command(c) => c.message.clone(),
        ErrorKind::InvalidTlsConfig { message, .. } => format!("TLS: {message}"),
        _ => e.to_string(),
    };
    let hint = if !tls_on && (what.contains("unexpected end of file") || what.contains("reset by peer")) {
        " (the server closed the connection; it may require TLS)"
    } else {
        ""
    };
    format!("Cannot connect to {addr}: {what}{hint}")
}

/// The server's name for an error code (write errors carry only the number).
fn name_code(code: i32, name: Option<&str>) -> String {
    if let Some(n) = name.filter(|n| !n.is_empty()) {
        return n.to_string();
    }
    match code {
        2 => "BadValue",
        9 => "FailedToParse",
        11 => "UserNotFound",
        13 => "Unauthorized",
        14 => "TypeMismatch",
        26 => "NamespaceNotFound",
        50 => "MaxTimeMSExpired",
        66 => "ImmutableField",
        112 => "WriteConflict",
        121 => "DocumentValidationFailure",
        10334 => "BSONObjectTooLarge",
        11000 | 11001 => "DuplicateKey",
        _ => return code.to_string(),
    }
    .to_string()
}

/// Converts a driver error, keeping the server's code name.
pub(crate) fn mongo_err(e: mongodb::error::Error) -> anyhow::Error {
    use mongodb::error::{ErrorKind, WriteFailure};
    let (msg, code) = match e.kind.as_ref() {
        ErrorKind::Command(c) => {
            (c.message.clone(), Some(if c.code_name.is_empty() { c.code.to_string() } else { c.code_name.clone() }))
        }
        ErrorKind::Write(WriteFailure::WriteError(w)) => {
            (w.message.clone(), Some(name_code(w.code, w.code_name.as_deref())))
        }
        ErrorKind::Write(WriteFailure::WriteConcernError(w)) => {
            (format!("Write concern error: {}", w.message), Some(w.code_name.clone()))
        }
        ErrorKind::InsertMany(m) => {
            let first = m.write_errors.as_ref().and_then(|v| v.first());
            match first {
                Some(w) => (
                    format!("Document {}: {}", w.index + 1, w.message),
                    Some(name_code(w.code, w.code_name.as_deref())),
                ),
                None => (e.to_string(), None),
            }
        }
        ErrorKind::Authentication { message, .. } => (format!("Authentication failed: {message}"), None),
        ErrorKind::ServerSelection { message, .. } => (selection_message(message), None),
        _ => (e.to_string(), None),
    };
    let mut d = DbError::new(msg);
    d.code = code;
    anyhow!(d)
}

impl MongoDriver {
    pub fn current_db(&self) -> String {
        self.current_db.lock().clone()
    }

    pub(crate) fn set_current_db(&self, db: &str) {
        *self.current_db.lock() = db.to_string();
    }
}

/// Opens a MongoDB connection (see the crate docs for what `config` may hold).
pub async fn connect(config: &ConnectionConfig, target: &NetTarget) -> anyhow::Result<Arc<dyn Driver>> {
    let mut plan = conn::options(config, target).await?;
    let default_db = plan.options.default_database.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| "test".into());
    // With one server there is no point waiting out server selection after its first failed check: report
    // the failure (refused, TLS, certificate...) at once.
    let single = plan.options.direct_connection == Some(true)
        || (plan.options.hosts.len() == 1
            && plan.options.repl_set_name.is_none()
            && plan.options.srv_service_name.is_none());
    let (fail_tx, mut fail_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if single {
        let tls_on = matches!(plan.options.tls, Some(mongodb::options::Tls::Enabled(_))) || plan.forwarder.is_some();
        plan.options.sdam_event_handler = Some(mongodb::event::EventHandler::callback(move |ev| {
            if let mongodb::event::sdam::SdamEvent::ServerHeartbeatFailed(f) = ev {
                let _ = fail_tx.send(check_failure(&f.server_address.to_string(), &f.failure, tls_on));
            }
        }));
    }
    let client = Client::with_options(plan.options.clone()).map_err(mongo_err)?;
    // The driver has read the certificate file; a temporary one can go.
    if let Some(p) = plan.temp_pem.take() {
        let _ = std::fs::remove_file(p);
    }
    let admin = client.database("admin");
    let first = async {
        tokio::select! {
            r = tokio::time::timeout(conn::CONNECT_TIMEOUT * 3, admin.run_command(doc! {"hello": 1})) => r.map_err(|_| anyhow!("Timed out connecting to MongoDB")),
            Some(msg) = fail_rx.recv() => Err(anyhow!(DbError::new(msg))),
        }
    };
    let hello = match first.await? {
        Ok(h) => h,
        // Servers before 4.4.2 / 5.0 only know isMaster.
        Err(e) if exec::code_of(&e) == Some(59) => admin.run_command(doc! {"isMaster": 1}).await.map_err(mongo_err)?,
        Err(e) => return Err(mongo_err(e)),
    };
    // Authentication happens on first use; make sure it worked.
    admin.run_command(doc! {"ping": 1}).await.map_err(mongo_err)?;
    let build: Document = admin.run_command(doc! {"buildInfo": 1}).await.unwrap_or_default();
    let version = build.get_str("version").unwrap_or("").to_string();
    let set_name = hello.get_str("setName").ok().map(str::to_string);
    let mongos = hello.get_str("msg") == Ok("isdbgrid");
    let mut details = Vec::new();
    let topology = match (&set_name, mongos) {
        (Some(s), _) => format!("Replica set {s}"),
        (None, true) => "Sharded cluster (mongos)".into(),
        _ => "Standalone".into(),
    };
    details.push(("Topology".to_string(), topology));
    if let Ok(me) = hello.get_str("me") {
        details.push(("Member".to_string(), me.to_string()));
    }
    let primary = hello.get_bool("isWritablePrimary").or_else(|_| hello.get_bool("ismaster")).unwrap_or(true);
    if set_name.is_some() {
        details.push(("Role".to_string(), if primary { "primary".into() } else { "secondary".into() }));
    }
    if let Ok(status) = admin.run_command(doc! {"serverStatus": 1, "repl": 0, "metrics": 0, "locks": 0}).await
        && let Ok(e) = status.get_document("storageEngine").and_then(|s| s.get_str("name"))
    {
        details.push(("Storage engine".to_string(), e.to_string()));
    }
    if plan.forwarder.is_some() {
        details.push(("TLS".to_string(), "rustls (local forwarder)".to_string()));
    } else if matches!(plan.options.tls, Some(mongodb::options::Tls::Enabled(_))) {
        details.push(("TLS".to_string(), "rustls".to_string()));
    }
    let mut label = if !config.url.trim().is_empty() {
        conn::url_hosts(config.url.trim())
    } else {
        let host = config.host_or_localhost();
        let port = if config.port == 0 { 27017 } else { config.port };
        if port == 27017 { host.to_string() } else { format!("{host}:{port}") }
    };
    if config.tunnel {
        label.push_str(&format!(" via {}", config.ssh.target()));
    }
    let max_wire = exec::number(hello.get("maxWireVersion")).unwrap_or(0);
    Ok(Arc::new(MongoDriver {
        client,
        _forwarder: plan.forwarder.take(),
        current_db: Mutex::new(default_db.clone()),
        default_db,
        read_only: config.read_only,
        transactions: (set_name.is_some() && max_wire >= 7) || (mongos && max_wire >= 8),
        version: if version.is_empty() { "MongoDB".into() } else { format!("MongoDB {version}") },
        label,
        details,
    }))
}

#[async_trait]
impl Driver for MongoDriver {
    fn kind(&self) -> DbKind {
        DbKind::MongoDb
    }

    fn info(&self) -> ServerInfo {
        let db = self.current_db();
        ServerInfo {
            version: self.version.clone(),
            label: format!("{}/{}", self.label, db),
            details: self.details.clone(),
            read_only: self.read_only,
            database: Some(db),
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            dialect: Dialect::Mongo,
            object_kinds: vec![ObjectKind::Collection, ObjectKind::View],
            edit: !self.read_only,
            transactions: false,
            explain: None,
            sql_filter: false,
        }
    }

    async fn catalog(&self) -> anyhow::Result<Catalog> {
        meta::catalog(self).await
    }

    async fn list_objects(&self, req: &ListRequest) -> anyhow::Result<Vec<ObjectSummary>> {
        meta::list_objects(self, req).await
    }

    async fn table_details(&self, table: &TableRef) -> anyhow::Result<TableDetails> {
        meta::table_details(self, table).await
    }

    async fn definition(&self, obj: &ObjectRef) -> anyhow::Result<Option<String>> {
        meta::definition(self, obj).await
    }

    async fn execute(&self, sql: &str, ctx: &ExecContext) -> anyhow::Result<()> {
        let started = Instant::now();
        let stmt = parse::parse_statement(sql).map_err(|e| anyhow!(e.into_db(sql)))?;
        let cmd = shell::interpret(stmt, &self.current_db()).map_err(|e| anyhow!(e.into_db(sql)))?;
        if cmd.writes() && (self.read_only || ctx.read_only) {
            let what = cmd.describe();
            return Err(anyhow!(DbError::new(format!(
                "This connection is read-only; `{what}` changes data and was not sent"
            ))));
        }
        exec::run(self, cmd, ctx, started).await
    }

    async fn browse(&self, req: &BrowseRequest, ctx: &ExecContext) -> anyhow::Result<BrowseInfo> {
        edit::browse(self, req, ctx).await
    }

    async fn count(&self, table: &TableRef, filter: Option<&str>) -> anyhow::Result<Option<u64>> {
        edit::count(self, table, filter).await
    }

    async fn apply(&self, changes: &[Change]) -> anyhow::Result<u64> {
        edit::apply(self, changes).await
    }

    fn cancel(&self) {
        // Every await in `execute` is raced against the run's cancel token; dropping the operation closes its
        // connection, and the server (4.2+) stops find/aggregate work when its client goes away.
    }

    async fn close(&self) {
        self.client.clone().shutdown().immediate(true).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_errors_read_well() {
        let m = "Server selection timeout: No available servers. Topology: { Type: Single, Servers: [ { Address: h:1, Type: Unknown, Error: Kind: I/O error: connection refused, labels: {}, source: None } ] }";
        assert_eq!(selection_message(m), "Cannot reach h:1: I/O error: connection refused");
        assert_eq!(selection_message("odd"), "Cannot reach the server: odd");
        assert_eq!(name_code(11000, None), "DuplicateKey");
        assert_eq!(name_code(5, Some("X")), "X");
    }
}
