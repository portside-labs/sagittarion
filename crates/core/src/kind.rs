use serde::{Deserialize, Serialize};

use crate::dialect::Dialect;

/// Every kind of database Sagittarion can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum DbKind {
    Postgres,
    CockroachDb,
    Sqlite,
    MySql,
    MariaDb,
    MongoDb,
    Redis,
    DuckDb,
    ClickHouse,
    SqlServer,
    Turso,
    Snowflake,
    Odbc,
}

/// Which connection fields a kind uses. The connection form is built from this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// host, port, user, password, database, TLS, optional SSH tunnel.
    Network,
    /// A file on this computer (or, for SQLite, on an SSH host).
    File,
    /// A URL plus a token (Turso).
    Url,
    /// Account identifier plus token or key pair (Snowflake).
    Account,
    /// A DSN or an ODBC connection string.
    ConnectionString,
}

impl DbKind {
    pub const ALL: [DbKind; 13] = [
        DbKind::Postgres,
        DbKind::CockroachDb,
        DbKind::MySql,
        DbKind::MariaDb,
        DbKind::Sqlite,
        DbKind::DuckDb,
        DbKind::SqlServer,
        DbKind::ClickHouse,
        DbKind::Snowflake,
        DbKind::Turso,
        DbKind::MongoDb,
        DbKind::Redis,
        DbKind::Odbc,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DbKind::Postgres => "PostgreSQL",
            DbKind::CockroachDb => "CockroachDB",
            DbKind::Sqlite => "SQLite",
            DbKind::MySql => "MySQL",
            DbKind::MariaDb => "MariaDB",
            DbKind::MongoDb => "MongoDB",
            DbKind::Redis => "Redis",
            DbKind::DuckDb => "DuckDB",
            DbKind::ClickHouse => "ClickHouse",
            DbKind::SqlServer => "SQL Server",
            DbKind::Turso => "Turso",
            DbKind::Snowflake => "Snowflake",
            DbKind::Odbc => "ODBC",
        }
    }

    /// Short description shown under the label when choosing a kind.
    pub fn blurb(self) -> &'static str {
        match self {
            DbKind::Postgres => "A PostgreSQL server, directly or through an SSH tunnel",
            DbKind::CockroachDb => "A CockroachDB cluster, self-hosted or in the cloud",
            DbKind::Sqlite => "An SQLite file on this computer or on a host you reach over SSH",
            DbKind::MySql => "A MySQL server, directly or through an SSH tunnel",
            DbKind::MariaDb => "A MariaDB server, directly or through an SSH tunnel",
            DbKind::MongoDb => "A MongoDB deployment, standalone, replica set or Atlas",
            DbKind::Redis => "A Redis or Valkey server",
            DbKind::DuckDb => "A DuckDB file on this computer, or an in-memory database",
            DbKind::ClickHouse => "A ClickHouse server over its HTTP interface",
            DbKind::SqlServer => "Microsoft SQL Server or Azure SQL",
            DbKind::Turso => "A Turso or libSQL database over HTTP",
            DbKind::Snowflake => "A Snowflake account, with a token or a key pair",
            DbKind::Odbc => "Any database with an ODBC driver, by DSN or connection string",
        }
    }

    pub fn endpoint(self) -> Endpoint {
        match self {
            DbKind::Sqlite | DbKind::DuckDb => Endpoint::File,
            DbKind::Turso => Endpoint::Url,
            DbKind::Snowflake => Endpoint::Account,
            DbKind::Odbc => Endpoint::ConnectionString,
            _ => Endpoint::Network,
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            DbKind::Postgres => 5432,
            DbKind::CockroachDb => 26257,
            DbKind::MySql | DbKind::MariaDb => 3306,
            DbKind::MongoDb => 27017,
            DbKind::Redis => 6379,
            DbKind::ClickHouse => 8123,
            DbKind::SqlServer => 1433,
            DbKind::Snowflake => 443,
            _ => 0,
        }
    }

    pub fn default_user(self) -> &'static str {
        match self {
            DbKind::Postgres => "postgres",
            DbKind::MySql | DbKind::MariaDb | DbKind::CockroachDb => "root",
            DbKind::SqlServer => "sa",
            DbKind::ClickHouse => "default",
            _ => "",
        }
    }

    pub fn dialect(self) -> Dialect {
        match self {
            DbKind::Postgres | DbKind::CockroachDb => Dialect::Postgres,
            DbKind::Sqlite | DbKind::Turso => Dialect::Sqlite,
            DbKind::MySql | DbKind::MariaDb => Dialect::MySql,
            DbKind::MongoDb => Dialect::Mongo,
            DbKind::Redis => Dialect::Redis,
            DbKind::DuckDb => Dialect::DuckDb,
            DbKind::ClickHouse => Dialect::ClickHouse,
            DbKind::SqlServer => Dialect::TSql,
            DbKind::Snowflake => Dialect::Snowflake,
            DbKind::Odbc => Dialect::Generic,
        }
    }

    /// Whether the kind speaks SQL (everything but MongoDB and Redis).
    pub fn is_sql(self) -> bool {
        !matches!(self, DbKind::MongoDb | DbKind::Redis)
    }

    /// Whether a connection of this kind can be reached through an SSH tunnel.
    pub fn supports_tunnel(self) -> bool {
        matches!(
            self,
            DbKind::Postgres
                | DbKind::CockroachDb
                | DbKind::MySql
                | DbKind::MariaDb
                | DbKind::MongoDb
                | DbKind::Redis
                | DbKind::ClickHouse
                | DbKind::SqlServer
        )
    }

    /// Whether the kind has a TLS setting on the connection form.
    pub fn supports_tls(self) -> bool {
        matches!(
            self,
            DbKind::Postgres
                | DbKind::CockroachDb
                | DbKind::MySql
                | DbKind::MariaDb
                | DbKind::MongoDb
                | DbKind::Redis
                | DbKind::ClickHouse
                | DbKind::SqlServer
        )
    }

    /// Two or three letters for the badge drawn where a logo would go.
    pub fn badge(self) -> &'static str {
        match self {
            DbKind::Postgres => "PG",
            DbKind::CockroachDb => "CR",
            DbKind::Sqlite => "SQ",
            DbKind::MySql => "My",
            DbKind::MariaDb => "Ma",
            DbKind::MongoDb => "Mo",
            DbKind::Redis => "Rd",
            DbKind::DuckDb => "Dk",
            DbKind::ClickHouse => "CH",
            DbKind::SqlServer => "MS",
            DbKind::Turso => "Tu",
            DbKind::Snowflake => "SF",
            DbKind::Odbc => "OD",
        }
    }

    /// Brand-ish colour for the badge, as RGB.
    pub fn color(self) -> [u8; 3] {
        match self {
            DbKind::Postgres => [0x4f, 0x8c, 0xd6],
            DbKind::CockroachDb => [0x8a, 0x63, 0xff],
            DbKind::Sqlite => [0x5a, 0xa9, 0xe6],
            DbKind::MySql => [0xf2, 0x9b, 0x2b],
            DbKind::MariaDb => [0xc0, 0x76, 0x5a],
            DbKind::MongoDb => [0x4d, 0xb3, 0x3d],
            DbKind::Redis => [0xe0, 0x4a, 0x3f],
            DbKind::DuckDb => [0xf5, 0xd0, 0x3b],
            DbKind::ClickHouse => [0xfa, 0xd6, 0x4b],
            DbKind::SqlServer => [0xc8, 0x3b, 0x3b],
            DbKind::Turso => [0x4f, 0xf8, 0xd2],
            DbKind::Snowflake => [0x29, 0xb5, 0xe8],
            DbKind::Odbc => [0x9a, 0x9c, 0xa8],
        }
    }
}

impl std::fmt::Display for DbKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}
