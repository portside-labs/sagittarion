//! Catalog and table metadata.
//!
//! The sidebar never loads a whole database: [`crate::Driver::catalog`] returns schema names with object
//! counts, [`crate::Driver::list_objects`] lists one kind in one schema when its node opens, and
//! [`crate::Driver::table_details`] fetches columns, keys, indexes and triggers for one table on demand.

use serde::{Deserialize, Serialize};

use crate::value::ValueKind;

/// A table, view or collection. `schema` is a PostgreSQL schema, a MySQL/ClickHouse database, a MongoDB
/// database, a Redis database (`db0`)... `catalog` is only used where three-part names exist (SQL Server,
/// Snowflake, DuckDB) and the object lives outside the current database.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub struct TableRef {
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub name: String,
}

impl TableRef {
    pub fn new(schema: Option<&str>, name: impl Into<String>) -> Self {
        TableRef { catalog: None, schema: schema.map(str::to_string), name: name.into() }
    }

    pub fn bare(name: impl Into<String>) -> Self {
        TableRef { catalog: None, schema: None, name: name.into() }
    }

    /// `schema.name` for display (unquoted).
    pub fn display(&self) -> String {
        let mut s = String::new();
        if let Some(c) = &self.catalog {
            s.push_str(c);
            s.push('.');
        }
        if let Some(sc) = &self.schema {
            s.push_str(sc);
            s.push('.');
        }
        s.push_str(&self.name);
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    ForeignTable,
    Function,
    Procedure,
    Index,
    Trigger,
    Sequence,
    Type,
    /// MongoDB.
    Collection,
    /// Redis.
    Key,
    Dictionary,
    Stage,
    Other,
}

impl ObjectKind {
    /// Group label in the sidebar.
    pub fn plural(self) -> &'static str {
        match self {
            ObjectKind::Table => "Tables",
            ObjectKind::View => "Views",
            ObjectKind::MaterializedView => "Materialized views",
            ObjectKind::ForeignTable => "Foreign tables",
            ObjectKind::Function => "Functions",
            ObjectKind::Procedure => "Procedures",
            ObjectKind::Index => "Indexes",
            ObjectKind::Trigger => "Triggers",
            ObjectKind::Sequence => "Sequences",
            ObjectKind::Type => "Types",
            ObjectKind::Collection => "Collections",
            ObjectKind::Key => "Keys",
            ObjectKind::Dictionary => "Dictionaries",
            ObjectKind::Stage => "Stages",
            ObjectKind::Other => "Other",
        }
    }

    pub fn singular(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::MaterializedView => "materialized view",
            ObjectKind::ForeignTable => "foreign table",
            ObjectKind::Function => "function",
            ObjectKind::Procedure => "procedure",
            ObjectKind::Index => "index",
            ObjectKind::Trigger => "trigger",
            ObjectKind::Sequence => "sequence",
            ObjectKind::Type => "type",
            ObjectKind::Collection => "collection",
            ObjectKind::Key => "key",
            ObjectKind::Dictionary => "dictionary",
            ObjectKind::Stage => "stage",
            ObjectKind::Other => "object",
        }
    }

    /// Objects that hold rows and open in a data tab.
    pub fn is_relation(self) -> bool {
        matches!(
            self,
            ObjectKind::Table
                | ObjectKind::View
                | ObjectKind::MaterializedView
                | ObjectKind::ForeignTable
                | ObjectKind::Collection
                | ObjectKind::Dictionary
        )
    }
}

/// One schema (or database) in the catalog, with how many objects of each kind it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchemaSummary {
    pub name: String,
    /// Counts per kind, in display order. Kinds with no count known can be listed with `None`... a
    /// kind missing from here is not shown.
    pub counts: Vec<(ObjectKind, Option<u64>)>,
    /// A system schema (`pg_catalog`, `information_schema`, `sys`...), shown folded away.
    pub system: bool,
}

impl SchemaSummary {
    pub fn count(&self, kind: ObjectKind) -> Option<u64> {
        self.counts.iter().find(|(k, _)| *k == kind).and_then(|(_, n)| *n)
    }

    pub fn total(&self) -> u64 {
        self.counts.iter().filter_map(|(_, n)| *n).sum()
    }
}

/// The cheap first look at a database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Catalog {
    pub schemas: Vec<SchemaSummary>,
    /// The schema unqualified names resolve to (`public`, `dbo`, `main`...).
    pub default_schema: Option<String>,
    /// One implicit schema (SQLite, Turso): the sidebar shows its object groups at the top level.
    pub flat: bool,
}

/// One row of an object list: names only, no columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ObjectSummary {
    pub kind: Option<ObjectKind>,
    pub schema: Option<String>,
    pub name: String,
    /// Index, trigger: the table it belongs to.
    pub table: Option<String>,
    /// Function signature, Redis key type, view subtype...
    pub detail: Option<String>,
    pub row_estimate: Option<u64>,
    pub comment: Option<String>,
}

impl ObjectSummary {
    pub fn new(kind: ObjectKind, schema: Option<&str>, name: impl Into<String>) -> Self {
        ObjectSummary { kind: Some(kind), schema: schema.map(str::to_string), name: name.into(), ..Default::default() }
    }

    pub fn table_ref(&self) -> TableRef {
        TableRef { catalog: None, schema: self.schema.clone(), name: self.name.clone() }
    }

    pub fn kind(&self) -> ObjectKind {
        self.kind.unwrap_or(ObjectKind::Other)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ListRequest {
    pub schema: Option<String>,
    pub kind: Option<ObjectKind>,
    /// Name filter. SQL kinds: substring, case-insensitive. Redis: a `SCAN MATCH` pattern.
    pub filter: Option<String>,
    /// At most this many items (Redis keys, mostly); `None` means all.
    pub limit: Option<usize>,
}

/// A function, trigger or other object whose definition can be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ObjectRef {
    pub kind: Option<ObjectKind>,
    pub schema: Option<String>,
    pub name: String,
    pub table: Option<String>,
    /// Function identity arguments, to tell overloads apart.
    pub detail: Option<String>,
}

impl From<&ObjectSummary> for ObjectRef {
    fn from(o: &ObjectSummary) -> Self {
        ObjectRef {
            kind: o.kind,
            schema: o.schema.clone(),
            name: o.name.clone(),
            table: o.table.clone(),
            detail: o.detail.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub kind: ValueKind,
    pub nullable: bool,
    pub default: Option<String>,
    /// 1-based position in the primary key.
    pub pk: Option<u32>,
    /// Identity, auto increment, generated or computed: e.g. `identity (always)`, `generated`, `auto_increment`.
    pub extra: Option<String>,
    /// The server computes it; it cannot be written.
    pub read_only: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
    pub method: Option<String>,
    pub definition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ForeignKeyInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: TableRef,
    pub ref_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TriggerInfo {
    pub name: String,
    /// e.g. `BEFORE INSERT OR UPDATE`.
    pub timing: Option<String>,
    pub definition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TableDetails {
    pub table: TableRef,
    pub kind: Option<ObjectKind>,
    pub columns: Vec<ColumnInfo>,
    /// Primary key columns in key order.
    pub primary_key: Vec<String>,
    /// A pseudo column that identifies rows when there is no primary key (SQLite `rowid`, DuckDB `rowid`).
    pub rowid: Option<String>,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKeyInfo>,
    pub triggers: Vec<TriggerInfo>,
    /// CREATE statement, when the server can produce one.
    pub ddl: Option<String>,
    pub row_estimate: Option<u64>,
    pub comment: Option<String>,
    /// Facts for the structure view: engine, size, owner...
    pub extra: Vec<(String, String)>,
}

impl TableDetails {
    /// Columns that identify a row for editing: the primary key, else the rowid pseudo column.
    pub fn key_columns(&self) -> Vec<String> {
        if !self.primary_key.is_empty() {
            self.primary_key.clone()
        } else if let Some(r) = &self.rowid {
            vec![r.clone()]
        } else {
            Vec::new()
        }
    }

    pub fn is_view(&self) -> bool {
        matches!(self.kind, Some(ObjectKind::View) | Some(ObjectKind::MaterializedView))
    }

    pub fn column(&self, name: &str) -> Option<&ColumnInfo> {
        self.columns.iter().find(|c| c.name == name)
    }
}
