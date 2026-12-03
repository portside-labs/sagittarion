//! Saved connections.
//!
//! A [`ConnectionConfig`] is what the connection form edits and what is written to `connections.json`.
//! Secrets live in [`Secrets`], which is never serialized with the config: the app keeps them in the OS
//! keychain, or in memory only when the user chose not to save them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::kind::DbKind;

/// Mirrors libpq's `sslmode`; other kinds map it onto their own TLS switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// Plain connection.
    Disable,
    /// TLS when the server offers it, plain otherwise.
    #[default]
    Prefer,
    /// TLS, without checking the server's certificate (unless a CA file is given).
    Require,
    /// TLS, and the certificate must chain to the CA (system roots when no CA file is given).
    VerifyCa,
    /// As `VerifyCa`, and the host name must match the certificate.
    VerifyFull,
}

impl SslMode {
    pub const ALL: [SslMode; 5] =
        [SslMode::Disable, SslMode::Prefer, SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull];

    pub fn label(self) -> &'static str {
        match self {
            SslMode::Disable => "Disable",
            SslMode::Prefer => "Prefer",
            SslMode::Require => "Require",
            SslMode::VerifyCa => "Verify CA",
            SslMode::VerifyFull => "Verify full",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            SslMode::Disable => "No encryption",
            SslMode::Prefer => "Encrypt when the server supports it",
            SslMode::Require => "Always encrypt; trust any certificate",
            SslMode::VerifyCa => "Always encrypt; the certificate must be signed by a trusted CA",
            SslMode::VerifyFull => "As Verify CA, and the host name must match",
        }
    }

    pub fn enabled(self) -> bool {
        self != SslMode::Disable
    }

    pub fn verifies_chain(self) -> bool {
        matches!(self, SslMode::VerifyCa | SslMode::VerifyFull)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TlsConfig {
    pub mode: SslMode,
    /// PEM or DER file of the CA that signed the server certificate (libpq `sslrootcert`).
    pub ca_cert: String,
    /// Client certificate file (libpq `sslcert`).
    pub client_cert: String,
    /// Client private key file (libpq `sslkey`), possibly encrypted; see [`Secrets::tls_passphrase`].
    pub client_key: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SshAuth {
    #[default]
    Password,
    Key,
    Agent,
}

impl SshAuth {
    pub fn label(self) -> &'static str {
        match self {
            SshAuth::Password => "Password",
            SshAuth::Key => "Private key",
            SshAuth::Agent => "SSH agent",
        }
    }
}

/// How to reach a host over SSH: the host of a remote SQLite file, or the tunnel host for a server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: SshAuth,
    /// Private key file for [`SshAuth::Key`]; empty means try `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`.
    pub key_path: String,
}

impl Default for SshConfig {
    fn default() -> Self {
        SshConfig {
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: SshAuth::Password,
            key_path: String::new(),
        }
    }
}

impl SshConfig {
    pub fn target(&self) -> String {
        if self.port == 22 {
            format!("{}@{}", self.user, self.host)
        } else {
            format!("{}@{}:{}", self.user, self.host, self.port)
        }
    }
}

/// SSH details saved once and reused by any number of connections.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshProfile {
    pub id: String,
    pub name: String,
    pub ssh: SshConfig,
    pub save_secret: bool,
    #[serde(skip)]
    pub password: Option<String>,
    #[serde(skip)]
    pub passphrase: Option<String>,
}

/// Secrets for one connection. Never serialized with the config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Secrets {
    /// Database password.
    pub password: Option<String>,
    /// Bearer-style token: Turso auth token, Snowflake programmatic access token.
    pub token: Option<String>,
    /// Passphrase of an encrypted private key (TLS client key, Snowflake key pair).
    pub key_passphrase: Option<String>,
    pub ssh_password: Option<String>,
    pub ssh_passphrase: Option<String>,
}

impl Secrets {
    pub fn is_empty(&self) -> bool {
        self.password.is_none()
            && self.token.is_none()
            && self.key_passphrase.is_none()
            && self.ssh_password.is_none()
            && self.ssh_passphrase.is_none()
    }
}

/// Option keys understood by drivers, kept in [`ConnectionConfig::options`].
pub mod opt {
    /// Snowflake account identifier, e.g. `myorg-myaccount`.
    pub const ACCOUNT: &str = "account";
    pub const WAREHOUSE: &str = "warehouse";
    pub const ROLE: &str = "role";
    /// Default schema (Snowflake, SQL Server, DuckDB).
    pub const SCHEMA: &str = "schema";
    /// Snowflake: `pat` (programmatic access token) or `keypair`.
    pub const AUTH: &str = "auth";
    /// Snowflake key-pair authentication: PKCS#8 private key file.
    pub const PRIVATE_KEY_PATH: &str = "private_key_path";
    /// MongoDB: `true` to use a `mongodb+srv://` lookup.
    pub const SRV: &str = "srv";
    /// MongoDB authentication database.
    pub const AUTH_SOURCE: &str = "auth_source";
    pub const REPLICA_SET: &str = "replica_set";
    /// SQL Server: named instance.
    pub const INSTANCE: &str = "instance";
    /// SQL Server: `true` to accept a self-signed certificate.
    pub const TRUST_CERT: &str = "trust_server_certificate";
    /// SQL Server: application intent / name, etc. Free-form extra connection properties `k=v;k=v`.
    pub const EXTRA: &str = "extra";
    /// SQLite and DuckDB: `true` to create the file when it does not exist.
    pub const CREATE: &str = "create";
    /// SQLite: `true` to turn on foreign key enforcement (`PRAGMA foreign_keys = ON`).
    pub const FOREIGN_KEYS: &str = "foreign_keys";
}

/// A saved connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    /// Group the connection is listed under (an app, an environment...). Groups carry colours.
    pub group: Option<String>,
    /// Refuse writes where the database lets us (SQLite `query_only`, Postgres read-only transactions...).
    pub read_only: bool,
    /// Unix milliseconds.
    pub created_at: i64,
    pub last_used_at: Option<i64>,

    // Network servers.
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Database (or Redis database index, or MongoDB default database).
    pub database: String,
    pub tls: TlsConfig,

    /// Reach the server through [`Self::ssh`] (network kinds), or open the SQLite file on that host.
    pub tunnel: bool,
    pub ssh: SshConfig,
    /// Use a saved [`SshProfile`] instead of the inline `ssh` fields.
    pub ssh_profile_id: Option<String>,

    /// SQLite or DuckDB file. For SQLite with `tunnel` set, a path on the SSH host (`~` expands there).
    pub path: String,

    /// Turso database URL (`libsql://…` or `https://…`), MongoDB connection string (overrides the fields),
    /// or an ODBC connection string / DSN name.
    pub url: String,

    /// Kind-specific settings, see [`opt`].
    pub options: BTreeMap<String, String>,

    /// Whether the secrets below should be saved to the keychain.
    pub save_secrets: bool,
    #[serde(skip)]
    pub secrets: Secrets,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        ConnectionConfig::new(DbKind::Postgres)
    }
}

impl ConnectionConfig {
    pub fn new(kind: DbKind) -> Self {
        let mut c = ConnectionConfig {
            id: uuid::Uuid::new_v4().to_string(),
            name: String::new(),
            kind,
            group: None,
            read_only: false,
            created_at: 0,
            last_used_at: None,
            host: String::new(),
            port: kind.default_port(),
            user: kind.default_user().to_string(),
            database: String::new(),
            tls: TlsConfig::default(),
            tunnel: false,
            ssh: SshConfig::default(),
            ssh_profile_id: None,
            path: String::new(),
            url: String::new(),
            options: BTreeMap::new(),
            save_secrets: true,
            secrets: Secrets::default(),
        };
        c.reset_for_kind(kind);
        c
    }

    /// Defaults that differ by kind, applied when the kind changes on the form.
    pub fn reset_for_kind(&mut self, kind: DbKind) {
        self.kind = kind;
        self.port = kind.default_port();
        if self.user.is_empty() || DbKind::ALL.iter().any(|k| k.default_user() == self.user) {
            self.user = kind.default_user().to_string();
        }
        self.tls.mode = match kind {
            DbKind::Postgres | DbKind::CockroachDb | DbKind::MySql | DbKind::MariaDb => SslMode::Prefer,
            DbKind::SqlServer => SslMode::Require,
            _ => SslMode::Disable,
        };
        if kind == DbKind::Snowflake && !self.options.contains_key(opt::AUTH) {
            self.options.insert(opt::AUTH.into(), "pat".into());
        }
        if kind == DbKind::Redis && self.database.is_empty() {
            self.database = "0".into();
        }
    }

    pub fn option(&self, key: &str) -> &str {
        self.options.get(key).map(String::as_str).unwrap_or("")
    }

    pub fn option_bool(&self, key: &str) -> bool {
        matches!(self.option(key), "true" | "1" | "yes" | "on")
    }

    pub fn set_option(&mut self, key: &str, value: impl Into<String>) {
        let v = value.into();
        if v.is_empty() {
            self.options.remove(key);
        } else {
            self.options.insert(key.to_string(), v);
        }
    }

    /// A one-line description of where this connection points, for lists and tooltips.
    pub fn target(&self) -> String {
        use crate::kind::Endpoint;
        let base = match self.kind.endpoint() {
            Endpoint::File => {
                if self.path.is_empty() {
                    ":memory:".to_string()
                } else {
                    self.path.clone()
                }
            }
            Endpoint::Url => self.url.clone(),
            Endpoint::Account => {
                let acct = self.option(opt::ACCOUNT);
                if self.user.is_empty() { acct.to_string() } else { format!("{}@{}", self.user, acct) }
            }
            Endpoint::ConnectionString => {
                let s = self.url.trim();
                // Never show a password from a connection string.
                s.split(';')
                    .filter(|p| {
                        let k = p.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
                        k != "pwd" && k != "password"
                    })
                    .collect::<Vec<_>>()
                    .join(";")
            }
            Endpoint::Network => {
                if self.kind == DbKind::MongoDb && !self.url.is_empty() {
                    return redact_url(&self.url);
                }
                let mut s = String::new();
                if !self.user.is_empty() {
                    s.push_str(&self.user);
                    s.push('@');
                }
                s.push_str(if self.host.is_empty() { "localhost" } else { &self.host });
                if self.port != 0 && self.port != self.kind.default_port() {
                    s.push_str(&format!(":{}", self.port));
                }
                if !self.database.is_empty() {
                    s.push('/');
                    s.push_str(&self.database);
                }
                s
            }
        };
        if self.tunnel && self.kind != DbKind::Sqlite {
            format!("{base} via {}", self.ssh.target())
        } else if self.tunnel {
            format!("{}:{}", self.ssh.target(), base)
        } else {
            base
        }
    }

    /// The host to dial: `localhost` when empty.
    pub fn host_or_localhost(&self) -> &str {
        if self.host.trim().is_empty() { "localhost" } else { self.host.trim() }
    }
}

/// Replaces the password in a URL's userinfo with `***`.
pub fn redact_url(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let rest = &url[scheme_end + 3..];
        let auth_end = rest.find('/').unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        if let Some(at) = auth.rfind('@') {
            let userinfo = &auth[..at];
            if let Some(colon) = userinfo.find(':') {
                return format!("{}{}:***{}", &url[..scheme_end + 3], &userinfo[..colon], &rest[at..]);
            }
        }
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_passwords() {
        assert_eq!(redact_url("mongodb://bob:secret@host:27017/db"), "mongodb://bob:***@host:27017/db");
        assert_eq!(redact_url("mongodb://host/db"), "mongodb://host/db");
    }

    #[test]
    fn secrets_are_not_serialized() {
        let mut c = ConnectionConfig::new(DbKind::Postgres);
        c.secrets.password = Some("hunter2".into());
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("hunter2"));
        let back: ConnectionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.secrets.password, None);
    }

    #[test]
    fn odbc_target_hides_password() {
        let mut c = ConnectionConfig::new(DbKind::Odbc);
        c.url = "Driver={x};Server=h;UID=u;PWD=p".into();
        assert_eq!(c.target(), "Driver={x};Server=h;UID=u");
    }
}

/// Where a network driver dials. Usually the configured host and port; through an SSH tunnel, a local
/// forwarded port, while TLS still checks the configured host name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetTarget {
    pub host: String,
    pub port: u16,
    /// The host name TLS verifies and sends as SNI.
    pub tls_host: String,
}

impl NetTarget {
    pub fn direct(cfg: &ConnectionConfig) -> Self {
        let host = cfg.host_or_localhost().to_string();
        let port = if cfg.port == 0 { cfg.kind.default_port() } else { cfg.port };
        NetTarget { tls_host: host.clone(), host, port }
    }

    pub fn tunneled(cfg: &ConnectionConfig, local_port: u16) -> Self {
        NetTarget { host: "127.0.0.1".into(), port: local_port, tls_host: cfg.host_or_localhost().to_string() }
    }

    pub fn is_tunneled(&self) -> bool {
        self.host != self.tls_host
    }
}
