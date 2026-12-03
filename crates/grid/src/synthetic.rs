//! Synthetic data for demos and benchmarks: any number of rows, computed from the row index, so a
//! hundred million rows cost nothing to "load".

use sag_core::{Cell, ValueKind};

use crate::{CellState, ColumnHeader, GridEvent, GridModel, RowState};

/// How a synthetic column makes its values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gen {
    Id,
    Uuid,
    Name,
    Email,
    City,
    Status,
    Decimal,
    Float,
    SmallInt,
    Int,
    BigUnsigned,
    Bool,
    Timestamp,
    Date,
    Note,
    LongText,
    Bytes,
    Json,
    Word,
}

struct Column {
    name: String,
    type_name: &'static str,
    kind: ValueKind,
    source: Gen,
    /// Percent of NULLs.
    nulls: u64,
    seed: u64,
}

const BASE: &[(&str, &str, ValueKind, Gen, u64)] = &[
    ("id", "bigint", ValueKind::Int, Gen::Id, 0),
    ("uuid", "uuid", ValueKind::Uuid, Gen::Uuid, 0),
    ("name", "text", ValueKind::Text, Gen::Name, 2),
    ("email", "varchar(255)", ValueKind::Text, Gen::Email, 6),
    ("city", "text", ValueKind::Text, Gen::City, 10),
    ("status", "text", ValueKind::Text, Gen::Status, 0),
    ("amount", "numeric(12,2)", ValueKind::Decimal, Gen::Decimal, 4),
    ("price", "double precision", ValueKind::Float, Gen::Float, 5),
    ("qty", "integer", ValueKind::Int, Gen::SmallInt, 3),
    ("active", "boolean", ValueKind::Bool, Gen::Bool, 8),
    ("created_at", "timestamptz", ValueKind::Timestamp, Gen::Timestamp, 0),
    ("birth_date", "date", ValueKind::Date, Gen::Date, 15),
    ("notes", "text", ValueKind::Text, Gen::Note, 35),
    ("payload", "bytea", ValueKind::Binary, Gen::Bytes, 20),
    ("score", "real", ValueKind::Float, Gen::Float, 10),
    ("login_count", "bigint", ValueKind::Int, Gen::Int, 2),
    ("metadata", "jsonb", ValueKind::Json, Gen::Json, 12),
    ("description", "text", ValueKind::Text, Gen::LongText, 25),
    ("checksum", "uint64", ValueKind::Int, Gen::BigUnsigned, 0),
    ("verified", "boolean", ValueKind::Bool, Gen::Bool, 30),
    ("category", "varchar(32)", ValueKind::Text, Gen::Word, 5),
    ("balance", "numeric(18,4)", ValueKind::Decimal, Gen::Decimal, 7),
    ("last_seen", "timestamp", ValueKind::Timestamp, Gen::Timestamp, 20),
    ("rating", "smallint", ValueKind::Int, Gen::SmallInt, 40),
    ("referrer", "text", ValueKind::Text, Gen::Email, 50),
    ("weight", "float8", ValueKind::Float, Gen::Float, 9),
    ("thumbnail", "blob", ValueKind::Binary, Gen::Bytes, 60),
    ("region", "text", ValueKind::Text, Gen::City, 3),
    ("tag", "text", ValueKind::Text, Gen::Word, 0),
    ("updated_on", "date", ValueKind::Date, Gen::Date, 5),
];

/// A read-only model of `rows` computed rows: ints, floats, decimals (as text), text, long
/// multi-line text, NULLs, booleans, timestamps, JSON and bytes.
pub struct SyntheticModel {
    rows: u64,
    descending: bool,
    columns: Vec<Column>,
    names: Vec<String>,
    emails: Vec<String>,
    cities: Vec<&'static str>,
    words: Vec<&'static str>,
    notes: Vec<String>,
    long: Vec<String>,
    stamps: Vec<String>,
    dates: Vec<String>,
    uuids: Vec<String>,
    decimals: Vec<String>,
    json: Vec<String>,
    blobs: Vec<Vec<u8>>,
}

const POOL: usize = 1024;

fn mix(mut x: u64) -> u64 {
    // splitmix64
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

const FIRST: &[&str] = &[
    "Ada", "Grace", "Alan", "Edsger", "Barbara", "Donald", "Frances", "Ken", "Dennis", "Margaret", "Linus", "Guido",
    "Bjarne", "Niklaus", "Leslie", "Tony", "Radia", "Sophie", "Yukihiro", "José", "Zoë", "Åsa", "Łukasz", "Mei",
];
const LAST: &[&str] = &[
    "Lovelace",
    "Hopper",
    "Turing",
    "Dijkstra",
    "Liskov",
    "Knuth",
    "Allen",
    "Thompson",
    "Ritchie",
    "Hamilton",
    "Torvalds",
    "van Rossum",
    "Stroustrup",
    "Wirth",
    "Lamport",
    "Hoare",
    "Perlman",
    "Wilson",
    "Matsumoto",
    "Valim",
];
const CITIES: &[&str] = &[
    "Amsterdam",
    "Berlin",
    "Cape Town",
    "Dublin",
    "Edinburgh",
    "Florianópolis",
    "Göteborg",
    "Helsinki",
    "Istanbul",
    "Jakarta",
    "Kraków",
    "Lisbon",
    "Montréal",
    "Nairobi",
    "Osaka",
    "Porto",
    "Québec",
    "Reykjavík",
    "São Paulo",
    "Tōkyō",
    "Utrecht",
    "Valparaíso",
    "Wellington",
    "Xi'an",
    "Yerevan",
    "Zürich",
];
const WORDS: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet", "kilo", "lima",
    "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango", "uniform", "victor", "whiskey",
];
const STATUS: &[&str] = &["active", "pending", "suspended", "closed", "trial"];
const LOREM: &str = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut \
labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex \
ea commodo consequat. Duis aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat nulla \
pariatur. Excepteur sint occaecat cupidatat non proident, sunt in culpa qui officia deserunt mollit anim id est \
laborum. ";

impl SyntheticModel {
    /// The standard 30 columns.
    pub fn new(rows: u64) -> Self {
        Self::with_columns(rows, BASE.len())
    }

    /// `columns` columns, repeating the 30 base kinds (named `name_2`, `name_3`... after the first round).
    pub fn with_columns(rows: u64, columns: usize) -> Self {
        let columns = (0..columns)
            .map(|i| {
                let (name, type_name, kind, source, nulls) = BASE[i % BASE.len()];
                let round = i / BASE.len();
                let source = if round > 0 && source == Gen::Id { Gen::Int } else { source };
                Column {
                    name: if round == 0 { name.to_string() } else { format!("{name}_{}", round + 1) },
                    type_name,
                    kind,
                    source,
                    nulls,
                    seed: mix(i as u64 + 1),
                }
            })
            .collect();

        let pick =
            |list: &[&'static str], i: usize, salt: u64| list[(mix(i as u64 ^ salt) % list.len() as u64) as usize];
        let names = (0..POOL).map(|i| format!("{} {}", pick(FIRST, i, 1), pick(LAST, i, 2))).collect();
        let emails = (0..POOL)
            .map(|i| {
                let first = pick(FIRST, i, 3).to_lowercase();
                let last = pick(LAST, i, 4).to_lowercase().replace(' ', "");
                format!("{first}.{last}{}@example.{}", i % 97, ["com", "org", "io", "dev"][i % 4])
            })
            .collect();
        let notes = (0..POOL)
            .map(|i| {
                let h = mix(i as u64 ^ 77);
                match h % 5 {
                    0 => format!("Call back on {}\nThen email the {} team", pick(WORDS, i, 5), pick(WORDS, i, 6)),
                    1 => format!("{}\ttab\tseparated\tnote", pick(WORDS, i, 7)),
                    2 => format!("Said \"{}\" twice", pick(WORDS, i, 8)),
                    3 => String::new(),
                    _ => format!("{} {} {}", pick(WORDS, i, 9), pick(WORDS, i, 10), pick(WORDS, i, 11)),
                }
            })
            .collect();
        let long = (0..64)
            .map(|i| {
                // Mostly a few hundred characters with line breaks; one of them 2 MB.
                let n = if i == 7 { 2 << 20 } else { 200 + (mix(i) % 2000) as usize };
                let mut s = String::with_capacity(n + LOREM.len());
                let mut line = 0;
                while s.len() < n {
                    s.push_str(LOREM);
                    line += 1;
                    if line % 2 == 0 {
                        s.push_str("\n\n");
                    }
                }
                s.truncate(n);
                s
            })
            .collect();
        let stamps = (0..POOL)
            .map(|i| {
                let h = mix(i as u64 ^ 99);
                format!(
                    "20{:02}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}+00",
                    15 + h % 11,
                    1 + (h >> 8) % 12,
                    1 + (h >> 16) % 28,
                    (h >> 24) % 24,
                    (h >> 32) % 60,
                    (h >> 40) % 60,
                    (h >> 48) % 1000
                )
            })
            .collect();
        let dates = (0..POOL)
            .map(|i| {
                let h = mix(i as u64 ^ 123);
                format!("19{:02}-{:02}-{:02}", 40 + h % 60, 1 + (h >> 8) % 12, 1 + (h >> 16) % 28)
            })
            .collect();
        let uuids = (0..POOL)
            .map(|i| {
                let a = mix(i as u64 ^ 555);
                let b = mix(i as u64 ^ 556);
                format!(
                    "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
                    a >> 32,
                    (a >> 16) & 0xffff,
                    a & 0xfff,
                    0x8000 | (b >> 48) & 0x3fff,
                    b & 0xffff_ffff_ffff
                )
            })
            .collect();
        let decimals = (0..POOL)
            .map(|i| {
                let h = mix(i as u64 ^ 31);
                let cents = (h % 10_000_000) as i64 - 1_000_000;
                format!("{}{}.{:02}", if cents < 0 { "-" } else { "" }, cents.abs() / 100, cents.abs() % 100)
            })
            .collect();
        let json = (0..POOL)
            .map(|i| {
                format!(
                    "{{\"plan\": \"{}\", \"seats\": {}, \"flags\": [\"{}\", \"{}\"]}}",
                    pick(WORDS, i, 12),
                    i % 50,
                    pick(WORDS, i, 13),
                    pick(WORDS, i, 14)
                )
            })
            .collect();
        let blobs = (0..POOL)
            .map(|i| {
                let n = 4 + (mix(i as u64 ^ 9) % 60) as usize;
                (0..n).map(|j| mix((i * 131 + j) as u64) as u8).collect()
            })
            .collect();

        Self {
            rows,
            descending: false,
            columns,
            names,
            emails,
            cities: CITIES.to_vec(),
            words: WORDS.to_vec(),
            notes,
            long,
            stamps,
            dates,
            uuids,
            decimals,
            json,
            blobs,
        }
    }

    /// Simulates a result that is still streaming in.
    pub fn set_row_count(&mut self, rows: u64) {
        self.rows = rows;
    }

    /// Shows the rows in reverse order (the `id` column sorted descending).
    pub fn set_descending(&mut self, descending: bool) {
        self.descending = descending;
    }

    pub fn is_descending(&self) -> bool {
        self.descending
    }
}

impl GridModel for SyntheticModel {
    fn row_count(&self) -> u64 {
        self.rows
    }

    fn column_count(&self) -> usize {
        self.columns.len()
    }

    fn column(&self, col: usize) -> ColumnHeader<'_> {
        let c = &self.columns[col];
        ColumnHeader { name: &c.name, type_name: c.type_name, kind: c.kind, key: c.source == Gen::Id }
    }

    fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        let row = if self.descending { self.rows.saturating_sub(row + 1) } else { row };
        let c = &self.columns[col];
        let h = mix(row ^ c.seed);
        if c.nulls > 0 && h % 100 < c.nulls {
            return Cell::Null;
        }
        let i = ((h >> 20) % POOL as u64) as usize;
        match c.source {
            Gen::Id => Cell::Int(row as i64 + 1),
            Gen::Uuid => Cell::Text(&self.uuids[i]),
            Gen::Name => Cell::Text(&self.names[i]),
            Gen::Email => Cell::Text(&self.emails[i]),
            Gen::City => Cell::Text(self.cities[i % self.cities.len()]),
            Gen::Status => Cell::Text(STATUS[i % STATUS.len()]),
            Gen::Word => Cell::Text(self.words[i % self.words.len()]),
            Gen::Decimal => Cell::Text(&self.decimals[i]),
            Gen::Float => {
                Cell::Float(((h >> 11) as f64 / (1u64 << 53) as f64 * 2000.0 - 500.0 * 100.0).round() / 100.0)
            }
            Gen::SmallInt => Cell::Int((h >> 7) as i64 % 1000),
            Gen::Int => Cell::Int((h >> 3) as i64 % 10_000_000 - 1_000),
            Gen::BigUnsigned => Cell::UInt(h),
            Gen::Bool => Cell::Bool(h & (1 << 40) != 0),
            Gen::Timestamp => Cell::Text(&self.stamps[i]),
            Gen::Date => Cell::Text(&self.dates[i]),
            Gen::Note => Cell::Text(&self.notes[i]),
            Gen::LongText => Cell::Text(&self.long[i % self.long.len()]),
            Gen::Json => Cell::Text(&self.json[i]),
            Gen::Bytes => Cell::Bytes(&self.blobs[i]),
        }
    }
}

/// A value in an [`EditableModel`].
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
}

impl Value {
    fn cell(&self) -> Cell<'_> {
        match self {
            Value::Null => Cell::Null,
            Value::Int(v) => Cell::Int(*v),
            Value::Float(v) => Cell::Float(*v),
            Value::Bool(v) => Cell::Bool(*v),
            Value::Text(v) => Cell::Text(v),
        }
    }

    /// Parses text typed into the editor for a column of `kind`; `None` if it does not parse.
    fn parse(kind: ValueKind, text: &str) -> Option<Value> {
        let t = text.trim();
        match kind {
            ValueKind::Int => t.parse().ok().map(Value::Int),
            ValueKind::Float | ValueKind::Decimal => t.parse().ok().map(Value::Float),
            ValueKind::Bool => match t.to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" => Some(Value::Bool(true)),
                "false" | "f" | "0" | "no" => Some(Value::Bool(false)),
                _ => None,
            },
            _ => Some(Value::Text(text.to_string())),
        }
    }

    fn cmp(&self, other: &Value) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        match (self, other) {
            (Value::Null, Value::Null) => Equal,
            (Value::Null, _) => Greater,
            (_, Value::Null) => Less,
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            _ => Equal,
        }
    }
}

struct EditColumn {
    name: &'static str,
    type_name: &'static str,
    kind: ValueKind,
    key: bool,
}

struct EditRow {
    values: Vec<Value>,
    original: Vec<Value>,
    /// Text the app could not parse for the column, shown as typed.
    invalid: Vec<Option<String>>,
    state: RowState,
}

/// A small in-memory table that applies the grid's editing events the way the app would: edits,
/// NULLs, inserts and deletes are staged (and shown as such) until [`EditableModel::commit`].
pub struct EditableModel {
    columns: Vec<EditColumn>,
    rows: Vec<EditRow>,
}

impl Default for EditableModel {
    fn default() -> Self {
        Self::new()
    }
}

impl EditableModel {
    /// A dozen customers.
    pub fn new() -> Self {
        let columns = vec![
            EditColumn { name: "id", type_name: "integer", kind: ValueKind::Int, key: true },
            EditColumn { name: "name", type_name: "text", kind: ValueKind::Text, key: false },
            EditColumn { name: "email", type_name: "varchar(255)", kind: ValueKind::Text, key: false },
            EditColumn { name: "balance", type_name: "double precision", kind: ValueKind::Float, key: false },
            EditColumn { name: "active", type_name: "boolean", kind: ValueKind::Bool, key: false },
            EditColumn { name: "city", type_name: "text", kind: ValueKind::Text, key: false },
            EditColumn { name: "notes", type_name: "text", kind: ValueKind::Text, key: false },
        ];
        let rows = (0..12)
            .map(|i| {
                let first = FIRST[i % FIRST.len()];
                let last = LAST[(i * 7) % LAST.len()];
                let values = vec![
                    Value::Int(i as i64 + 1),
                    Value::Text(format!("{first} {last}")),
                    if i % 5 == 3 { Value::Null } else { Value::Text(format!("{}@example.com", first.to_lowercase())) },
                    Value::Float(((mix(i as u64) % 200_000) as f64 - 20_000.0) / 100.0),
                    Value::Bool(i % 3 != 0),
                    Value::Text(CITIES[(i * 5) % CITIES.len()].to_string()),
                    if i % 4 == 1 { Value::Null } else { Value::Text(format!("Prefers {}", WORDS[i % WORDS.len()])) },
                ];
                EditRow { original: values.clone(), invalid: vec![None; values.len()], values, state: RowState::Normal }
            })
            .collect();
        Self { columns, rows }
    }

    /// Applies an editing event from the grid. Returns whether anything changed.
    pub fn apply(&mut self, event: &GridEvent) -> bool {
        match event {
            GridEvent::CommitEdit { row, col, text } => self.set_text(*row, *col, text),
            GridEvent::SetNull { row, col } => self.set_value(*row, *col, Value::Null),
            GridEvent::DeleteRows { rows } => {
                let mut changed = false;
                // Staged inserts just go; other rows are marked (again: unmarked).
                let mut remove = Vec::new();
                for &r in rows {
                    let Some(row) = self.rows.get_mut(r as usize) else { continue };
                    changed = true;
                    match row.state {
                        RowState::New => remove.push(r as usize),
                        RowState::Deleted => row.state = RowState::Normal,
                        RowState::Normal => row.state = RowState::Deleted,
                    }
                }
                remove.sort_unstable();
                for r in remove.into_iter().rev() {
                    self.rows.remove(r);
                }
                changed
            }
            _ => false,
        }
    }

    fn set_text(&mut self, row: u64, col: usize, text: &str) -> bool {
        let kind = self.columns[col].kind;
        let Some(r) = self.rows.get_mut(row as usize) else { return false };
        match Value::parse(kind, text) {
            Some(v) => {
                r.invalid[col] = None;
                r.values[col] = v;
            }
            None => r.invalid[col] = Some(text.to_string()),
        }
        true
    }

    fn set_value(&mut self, row: u64, col: usize, v: Value) -> bool {
        let Some(r) = self.rows.get_mut(row as usize) else { return false };
        r.invalid[col] = None;
        r.values[col] = v;
        true
    }

    /// Stages a new row at the end (with the next id) and returns its index.
    pub fn insert_row(&mut self) -> u64 {
        let next = self.rows.iter().filter_map(|r| if let Value::Int(v) = r.values[0] { Some(v) } else { None }).max();
        let mut values = vec![Value::Null; self.columns.len()];
        values[0] = Value::Int(next.unwrap_or(0) + 1);
        self.rows.push(EditRow {
            original: vec![Value::Null; values.len()],
            invalid: vec![None; values.len()],
            values,
            state: RowState::New,
        });
        self.rows.len() as u64 - 1
    }

    /// Whether anything is staged.
    pub fn is_dirty(&self) -> bool {
        self.rows
            .iter()
            .any(|r| r.state != RowState::Normal || r.values != r.original || r.invalid.iter().any(Option::is_some))
    }

    /// Makes the staged changes permanent (rows with invalid values keep them staged).
    pub fn commit(&mut self) {
        self.rows.retain(|r| r.state != RowState::Deleted);
        for r in &mut self.rows {
            if r.invalid.iter().all(Option::is_none) {
                r.original = r.values.clone();
                r.state = RowState::Normal;
            }
        }
    }

    /// Drops everything staged.
    pub fn revert(&mut self) {
        self.rows.retain(|r| r.state != RowState::New);
        for r in &mut self.rows {
            r.values = r.original.clone();
            r.invalid.iter_mut().for_each(|i| *i = None);
            r.state = RowState::Normal;
        }
    }

    /// Sorts the rows by a column (NULLs last).
    pub fn sort_by(&mut self, col: usize, descending: bool) {
        self.rows.sort_by(|a, b| {
            let o = a.values[col].cmp(&b.values[col]);
            if descending { o.reverse() } else { o }
        });
    }
}

impl GridModel for EditableModel {
    fn row_count(&self) -> u64 {
        self.rows.len() as u64
    }

    fn column_count(&self) -> usize {
        self.columns.len()
    }

    fn column(&self, col: usize) -> ColumnHeader<'_> {
        let c = &self.columns[col];
        ColumnHeader { name: c.name, type_name: c.type_name, kind: c.kind, key: c.key }
    }

    fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        let r = &self.rows[row as usize];
        match &r.invalid[col] {
            Some(text) => Cell::Text(text),
            None => r.values[col].cell(),
        }
    }

    fn row_state(&self, row: u64) -> RowState {
        self.rows[row as usize].state
    }

    fn cell_state(&self, row: u64, col: usize) -> CellState {
        let r = &self.rows[row as usize];
        if r.invalid[col].is_some() {
            CellState::Invalid
        } else if r.state == RowState::Normal && r.values[col] != r.original[col] {
            CellState::Edited
        } else {
            CellState::Normal
        }
    }

    fn can_edit(&self, _row: u64, col: usize) -> bool {
        // The key is not editable.
        !self.columns[col].key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_typed() {
        let m = SyntheticModel::new(50_000_000);
        assert_eq!(m.column_count(), 30);
        assert_eq!(m.cell(0, 0), Cell::Int(1));
        assert_eq!(m.cell(49_999_999, 0), Cell::Int(50_000_000));
        assert_eq!(m.cell(123, 5), m.cell(123, 5));
        let nulls = (0..1000).filter(|&r| m.cell(r, 12).is_null()).count();
        assert!(nulls > 200 && nulls < 500, "{nulls}");
        let mut m = m;
        m.set_descending(true);
        assert_eq!(m.cell(0, 0), Cell::Int(50_000_000));
        let wide = SyntheticModel::with_columns(10, 300);
        assert_eq!(wide.column(30).name, "id_2");
        assert!(!wide.column(30).key);
    }

    #[test]
    fn editable_model_stages_changes() {
        let mut m = EditableModel::new();
        assert!(!m.is_dirty());
        assert!(m.apply(&GridEvent::CommitEdit { row: 0, col: 3, text: "12.5".into() }));
        assert_eq!(m.cell(0, 3), Cell::Float(12.5));
        assert_eq!(m.cell_state(0, 3), CellState::Edited);
        m.apply(&GridEvent::CommitEdit { row: 1, col: 4, text: "maybe".into() });
        assert_eq!(m.cell_state(1, 4), CellState::Invalid);
        assert_eq!(m.cell(1, 4), Cell::Text("maybe"));
        m.apply(&GridEvent::SetNull { row: 2, col: 1 });
        assert!(m.cell(2, 1).is_null());
        let new = m.insert_row();
        assert_eq!(m.row_state(new), RowState::New);
        assert_eq!(m.cell(new, 0), Cell::Int(13));
        m.apply(&GridEvent::DeleteRows { rows: vec![5, new] });
        assert_eq!(m.row_count(), 12);
        assert_eq!(m.row_state(5), RowState::Deleted);
        assert!(m.is_dirty());
        m.revert();
        assert!(!m.is_dirty());
        assert!(!m.can_edit(0, 0));
        m.sort_by(0, true);
        assert_eq!(m.cell(0, 0), Cell::Int(12));
    }
}
