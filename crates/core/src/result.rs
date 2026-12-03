//! Columnar, append-only result storage.
//!
//! Drivers stream rows into a [`RowWriter`], which packs them into immutable [`Batch`]es of typed columns
//! (integers as `i64`, text in one byte arena per column with `u32` offsets, a null bitmap...). Batches are
//! published to a [`ResultSet`] as they fill, so the grid shows the first rows while the rest stream in.
//! Readers take a cheap [`Snapshot`] (a vector of `Arc`s) and read cells by row number without locking.
//!
//! There is no per-cell allocation: ten million rows of ten text columns is ten arenas per batch, not a
//! hundred million `String`s.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::schema::TableRef;
use crate::value::{Cell, Value, ValueKind};

// ---------------------------------------------------------------------------------------------------------
// Column metadata
// ---------------------------------------------------------------------------------------------------------

/// Where a result column was read from, when the server says (PostgreSQL, MySQL, SQLite do).
/// Lets the app edit query results in place when every key column of one table is present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSource {
    pub table: TableRef,
    pub column: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnMeta {
    pub name: String,
    /// The type as the database names it, e.g. `character varying(255)`, `Nullable(UInt64)`.
    pub type_name: String,
    pub kind: ValueKind,
    pub nullable: Option<bool>,
    pub source: Option<ColumnSource>,
    /// Not shown in the grid: a row key the app selected for editing (e.g. SQLite's rowid).
    pub hidden: bool,
}

impl ColumnMeta {
    pub fn new(name: impl Into<String>, type_name: impl Into<String>, kind: ValueKind) -> Self {
        let name = name.into();
        let hidden = name.starts_with("__sag_");
        ColumnMeta { name, type_name: type_name.into(), kind, nullable: None, source: None, hidden }
    }

    /// A column whose kind is read off its type name.
    pub fn typed(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        let type_name = type_name.into();
        let kind = ValueKind::from_type_name(&type_name);
        ColumnMeta::new(name, type_name, kind)
    }

    pub fn text(name: impl Into<String>) -> Self {
        ColumnMeta::new(name, "text", ValueKind::Text)
    }

    /// The storage a builder should start with for this column.
    pub fn storage(&self) -> Storage {
        match self.kind {
            ValueKind::Int => Storage::Auto,
            ValueKind::Float => Storage::Float,
            ValueKind::Bool => Storage::Bool,
            ValueKind::Binary => Storage::Bytes,
            ValueKind::Decimal
            | ValueKind::Text
            | ValueKind::Json
            | ValueKind::Date
            | ValueKind::Time
            | ValueKind::Timestamp
            | ValueKind::Interval
            | ValueKind::Uuid
            | ValueKind::Other => Storage::Text,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Storage primitives
// ---------------------------------------------------------------------------------------------------------

/// Variable-length values in one arena: `offsets[i]..offsets[i+1]` is value `i`.
#[derive(Debug, Clone, Default)]
pub struct StrBuf {
    offsets: Vec<u32>,
    data: Vec<u8>,
}

impl StrBuf {
    pub fn with_capacity(values: usize, bytes: usize) -> Self {
        let mut offsets = Vec::with_capacity(values + 1);
        offsets.push(0);
        StrBuf { offsets, data: Vec::with_capacity(bytes) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn push(&mut self, bytes: &[u8]) {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        self.data.extend_from_slice(bytes);
        self.offsets.push(self.data.len() as u32);
    }

    #[inline]
    pub fn get(&self, i: usize) -> &[u8] {
        let a = self.offsets[i] as usize;
        let b = self.offsets[i + 1] as usize;
        &self.data[a..b]
    }

    /// Value `i` as text. Text arenas only ever receive `&str`, so this cannot fail for them.
    #[inline]
    pub fn get_str(&self, i: usize) -> &str {
        let b = self.get(i);
        // SAFETY: text arenas are filled only through `push_str`, which takes valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(b) }
    }

    pub fn bytes(&self) -> usize {
        self.data.len() + self.offsets.len() * 4
    }

    fn shrink(&mut self) {
        self.data.shrink_to_fit();
        self.offsets.shrink_to_fit();
    }
}

/// A null bitmap: bit set means NULL.
#[derive(Debug, Clone, Default)]
pub struct Bitmap {
    words: Vec<u64>,
}

impl Bitmap {
    #[inline]
    pub fn get(&self, i: usize) -> bool {
        self.words.get(i >> 6).is_some_and(|w| w & (1u64 << (i & 63)) != 0)
    }

    #[inline]
    pub fn set(&mut self, i: usize) {
        let w = i >> 6;
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        self.words[w] |= 1u64 << (i & 63);
    }
}

/// How a column builder stores values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// Decided by the first non-null value.
    Auto,
    Int,
    UInt,
    Float,
    Bool,
    Text,
    Bytes,
    Mixed,
}

#[derive(Debug, Clone)]
pub enum ChunkData {
    Int(Vec<i64>),
    UInt(Vec<u64>),
    Float(Vec<f64>),
    Bool(Vec<bool>),
    Text(StrBuf),
    Bytes(StrBuf),
    /// Values of more than one type in one column (SQLite's dynamic typing, mostly).
    Mixed(Vec<Value>),
}

/// One column of one batch.
#[derive(Debug, Clone)]
pub struct ColumnChunk {
    pub data: ChunkData,
    pub nulls: Option<Bitmap>,
}

impl ColumnChunk {
    #[inline]
    pub fn is_null(&self, i: usize) -> bool {
        self.nulls.as_ref().is_some_and(|n| n.get(i))
    }

    #[inline]
    pub fn cell(&self, i: usize) -> Cell<'_> {
        if self.is_null(i) {
            return Cell::Null;
        }
        match &self.data {
            ChunkData::Int(v) => Cell::Int(v[i]),
            ChunkData::UInt(v) => Cell::UInt(v[i]),
            ChunkData::Float(v) => Cell::Float(v[i]),
            ChunkData::Bool(v) => Cell::Bool(v[i]),
            ChunkData::Text(s) => Cell::Text(s.get_str(i)),
            ChunkData::Bytes(s) => Cell::Bytes(s.get(i)),
            ChunkData::Mixed(v) => v[i].as_cell(),
        }
    }

    fn bytes(&self) -> usize {
        match &self.data {
            ChunkData::Int(v) => v.len() * 8,
            ChunkData::UInt(v) => v.len() * 8,
            ChunkData::Float(v) => v.len() * 8,
            ChunkData::Bool(v) => v.len(),
            ChunkData::Text(s) | ChunkData::Bytes(s) => s.bytes(),
            ChunkData::Mixed(v) => {
                v.len() * std::mem::size_of::<Value>()
                    + v.iter()
                        .map(|x| match x {
                            Value::Text(s) => s.len(),
                            Value::Bytes(b) => b.len(),
                            _ => 0,
                        })
                        .sum::<usize>()
            }
        }
    }
}

/// An immutable block of rows.
#[derive(Debug, Clone)]
pub struct Batch {
    pub len: usize,
    pub columns: Vec<ColumnChunk>,
    pub bytes: usize,
}

impl Batch {
    #[inline]
    pub fn cell(&self, row: usize, col: usize) -> Cell<'_> {
        self.columns[col].cell(row)
    }
}

// ---------------------------------------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------------------------------------

/// Accumulates one column of a batch.
#[derive(Debug)]
pub struct ColumnBuilder {
    storage: Storage,
    data: Option<ChunkData>,
    nulls: Bitmap,
    has_nulls: bool,
    /// Nulls seen before an `Auto` column learned its type.
    leading_nulls: usize,
    len: usize,
    initial: Storage,
}

impl ColumnBuilder {
    pub fn new(storage: Storage) -> Self {
        let mut b = ColumnBuilder {
            storage,
            data: None,
            nulls: Bitmap::default(),
            has_nulls: false,
            leading_nulls: 0,
            len: 0,
            initial: storage,
        };
        b.data = b.empty_data(storage);
        b
    }

    fn empty_data(&self, storage: Storage) -> Option<ChunkData> {
        Some(match storage {
            Storage::Auto => return None,
            Storage::Int => ChunkData::Int(Vec::new()),
            Storage::UInt => ChunkData::UInt(Vec::new()),
            Storage::Float => ChunkData::Float(Vec::new()),
            Storage::Bool => ChunkData::Bool(Vec::new()),
            Storage::Text => ChunkData::Text(StrBuf::with_capacity(0, 0)),
            Storage::Bytes => ChunkData::Bytes(StrBuf::with_capacity(0, 0)),
            Storage::Mixed => ChunkData::Mixed(Vec::new()),
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Switches an `Auto` column to `storage`, back-filling the nulls seen so far.
    fn settle(&mut self, storage: Storage) {
        debug_assert!(self.storage == Storage::Auto);
        self.storage = storage;
        let mut data = self.empty_data(storage).expect("concrete storage");
        for _ in 0..self.leading_nulls {
            push_default(&mut data);
        }
        self.data = Some(data);
    }

    /// Converts the column to `Mixed`, keeping every value so far.
    fn make_mixed(&mut self) {
        if self.storage == Storage::Mixed {
            return;
        }
        let n = self.len;
        let mut out: Vec<Value> = Vec::with_capacity(n + 1);
        match self.data.take() {
            None => out.resize(n, Value::Null),
            Some(data) => {
                let chunk = ColumnChunk { data, nulls: if self.has_nulls { Some(self.nulls.clone()) } else { None } };
                for i in 0..n {
                    out.push(chunk.cell(i).to_value());
                }
            }
        }
        self.storage = Storage::Mixed;
        self.data = Some(ChunkData::Mixed(out));
    }

    #[inline]
    pub fn push_null(&mut self) {
        let i = self.len;
        self.len += 1;
        self.has_nulls = true;
        self.nulls.set(i);
        match &mut self.data {
            None => self.leading_nulls += 1,
            Some(ChunkData::Mixed(v)) => v.push(Value::Null),
            Some(d) => push_default(d),
        }
    }

    #[inline]
    pub fn push_i64(&mut self, v: i64) {
        match self.storage {
            Storage::Auto => self.settle(Storage::Int),
            Storage::Int => {}
            Storage::UInt if v >= 0 => return self.push_u64(v as u64),
            Storage::Float => return self.push_f64(v as f64),
            Storage::Text => {
                // Integers in a text column (SQLite): keep the column textual rather than mixed when the
                // declared kind was text; the value's text is identical.
                let mut buf = [0u8; 24];
                let s = fmt_i64(v, &mut buf);
                return self.push_str(s);
            }
            Storage::Mixed => {}
            _ => self.make_mixed(),
        }
        self.len += 1;
        match self.data.as_mut().unwrap() {
            ChunkData::Int(d) => d.push(v),
            ChunkData::Mixed(d) => d.push(Value::Int(v)),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn push_u64(&mut self, v: u64) {
        match self.storage {
            Storage::Auto => self.settle(Storage::UInt),
            Storage::UInt | Storage::Mixed => {}
            Storage::Int if v <= i64::MAX as u64 => return self.push_i64(v as i64),
            Storage::Float => return self.push_f64(v as f64),
            Storage::Text => return self.push_str(&v.to_string()),
            _ => self.make_mixed(),
        }
        self.len += 1;
        match self.data.as_mut().unwrap() {
            ChunkData::UInt(d) => d.push(v),
            ChunkData::Mixed(d) => d.push(Value::UInt(v)),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn push_f64(&mut self, v: f64) {
        match self.storage {
            Storage::Auto => self.settle(Storage::Float),
            Storage::Float | Storage::Mixed => {}
            _ => self.make_mixed(),
        }
        self.len += 1;
        match self.data.as_mut().unwrap() {
            ChunkData::Float(d) => d.push(v),
            ChunkData::Mixed(d) => d.push(Value::Float(v)),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn push_bool(&mut self, v: bool) {
        match self.storage {
            Storage::Auto => self.settle(Storage::Bool),
            Storage::Bool | Storage::Mixed => {}
            _ => self.make_mixed(),
        }
        self.len += 1;
        match self.data.as_mut().unwrap() {
            ChunkData::Bool(d) => d.push(v),
            ChunkData::Mixed(d) => d.push(Value::Bool(v)),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn push_str(&mut self, v: &str) {
        match self.storage {
            Storage::Auto => self.settle(Storage::Text),
            Storage::Text | Storage::Mixed => {}
            _ => self.make_mixed(),
        }
        self.len += 1;
        match self.data.as_mut().unwrap() {
            ChunkData::Text(d) => d.push(v.as_bytes()),
            ChunkData::Mixed(d) => d.push(Value::Text(v.to_string())),
            _ => unreachable!(),
        }
    }

    /// Text that may not be valid UTF-8 (wire protocols): invalid sequences are replaced.
    #[inline]
    pub fn push_text_bytes(&mut self, v: &[u8]) {
        match std::str::from_utf8(v) {
            Ok(s) => self.push_str(s),
            Err(_) => self.push_str(&String::from_utf8_lossy(v)),
        }
    }

    #[inline]
    pub fn push_bytes(&mut self, v: &[u8]) {
        match self.storage {
            Storage::Auto => self.settle(Storage::Bytes),
            Storage::Bytes | Storage::Mixed => {}
            _ => self.make_mixed(),
        }
        self.len += 1;
        match self.data.as_mut().unwrap() {
            ChunkData::Bytes(d) => d.push(v),
            ChunkData::Mixed(d) => d.push(Value::Bytes(v.to_vec())),
            _ => unreachable!(),
        }
    }

    pub fn push_value(&mut self, v: Value) {
        match v {
            Value::Null | Value::Default => self.push_null(),
            Value::Bool(b) => self.push_bool(b),
            Value::Int(i) => self.push_i64(i),
            Value::UInt(u) => self.push_u64(u),
            Value::Float(f) => self.push_f64(f),
            Value::Text(s) => self.push_str(&s),
            Value::Bytes(b) => self.push_bytes(&b),
        }
    }

    pub fn push_cell(&mut self, c: Cell<'_>) {
        match c {
            Cell::Null => self.push_null(),
            Cell::Bool(b) => self.push_bool(b),
            Cell::Int(i) => self.push_i64(i),
            Cell::UInt(u) => self.push_u64(u),
            Cell::Float(f) => self.push_f64(f),
            Cell::Text(s) => self.push_str(s),
            Cell::Bytes(b) => self.push_bytes(b),
        }
    }

    /// Takes the column built so far, leaving the builder empty with its storage settled.
    fn take(&mut self) -> ColumnChunk {
        let n = self.len;
        let data = match self.data.take() {
            // Every value was NULL: store as text, it is the cheapest.
            None => {
                let mut s = StrBuf::with_capacity(n, 0);
                for _ in 0..n {
                    s.push(b"");
                }
                ChunkData::Text(s)
            }
            Some(mut d) => {
                if let ChunkData::Text(s) | ChunkData::Bytes(s) = &mut d {
                    s.shrink();
                }
                d
            }
        };
        let nulls = if self.has_nulls { Some(std::mem::take(&mut self.nulls)) } else { None };
        // A column that went mixed in one batch starts the next from its declared storage again.
        let next = if self.storage == Storage::Mixed { self.initial } else { self.storage };
        self.storage = next;
        self.data = self.empty_data(next);
        self.has_nulls = false;
        self.leading_nulls = 0;
        self.len = 0;
        ColumnChunk { data, nulls }
    }
}

fn push_default(d: &mut ChunkData) {
    match d {
        ChunkData::Int(v) => v.push(0),
        ChunkData::UInt(v) => v.push(0),
        ChunkData::Float(v) => v.push(0.0),
        ChunkData::Bool(v) => v.push(false),
        ChunkData::Text(s) | ChunkData::Bytes(s) => s.push(b""),
        ChunkData::Mixed(v) => v.push(Value::Null),
    }
}

/// Formats an integer into `buf` without allocating.
fn fmt_i64(v: i64, buf: &mut [u8; 24]) -> &str {
    let mut n = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if v < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    // SAFETY: only ASCII digits and '-' were written.
    unsafe { std::str::from_utf8_unchecked(&buf[i..]) }
}

/// Builds batches row by row.
#[derive(Debug)]
pub struct BatchBuilder {
    pub columns: Vec<ColumnBuilder>,
    rows: usize,
}

impl BatchBuilder {
    pub fn new(meta: &[ColumnMeta]) -> Self {
        BatchBuilder { columns: meta.iter().map(|m| ColumnBuilder::new(m.storage())).collect(), rows: 0 }
    }

    pub fn with_storage(storage: &[Storage]) -> Self {
        BatchBuilder { columns: storage.iter().map(|s| ColumnBuilder::new(*s)).collect(), rows: 0 }
    }

    #[inline]
    pub fn col(&mut self, i: usize) -> &mut ColumnBuilder {
        &mut self.columns[i]
    }

    /// Marks the current row complete. Columns that received no value get NULL.
    #[inline]
    pub fn end_row(&mut self) {
        self.rows += 1;
        for c in &mut self.columns {
            if c.len < self.rows {
                c.push_null();
            }
        }
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn take(&mut self) -> Batch {
        let len = self.rows;
        self.rows = 0;
        let columns: Vec<ColumnChunk> = self.columns.iter_mut().map(|c| c.take()).collect();
        let bytes = columns.iter().map(|c| c.bytes()).sum();
        Batch { len, columns, bytes }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Result sets
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Chunks {
    batches: Vec<Arc<Batch>>,
    /// First row number of each batch.
    starts: Vec<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ResultStatus {
    pub finished: bool,
    /// The row limit stopped the read; the server had more.
    pub truncated: bool,
    /// Rows were still arriving when the run was cancelled.
    pub cancelled: bool,
    pub elapsed: Option<Duration>,
    /// Time until the first batch was published.
    pub first_rows: Option<Duration>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The rows of one statement, filled by a driver while the UI reads them.
#[derive(Debug)]
pub struct ResultSet {
    pub id: u64,
    pub statement: String,
    pub columns: Vec<ColumnMeta>,
    chunks: RwLock<Chunks>,
    rows: AtomicU64,
    bytes: AtomicU64,
    status: Mutex<ResultStatus>,
    pub started: Instant,
}

impl ResultSet {
    pub fn new(statement: impl Into<String>, columns: Vec<ColumnMeta>) -> Self {
        ResultSet {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            statement: statement.into(),
            columns,
            chunks: RwLock::new(Chunks::default()),
            rows: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            status: Mutex::new(ResultStatus::default()),
            started: Instant::now(),
        }
    }

    /// A finished result from rows already in memory.
    pub fn from_rows(statement: impl Into<String>, columns: Vec<ColumnMeta>, rows: Vec<Vec<Value>>) -> Arc<Self> {
        let rs = Arc::new(ResultSet::new(statement, columns));
        let mut b = BatchBuilder::new(&rs.columns);
        for row in rows {
            for (i, v) in row.into_iter().enumerate().take(rs.columns.len()) {
                b.col(i).push_value(v);
            }
            b.end_row();
        }
        if b.rows() > 0 {
            rs.push(b.take());
        }
        rs.finish(false, false);
        rs
    }

    pub fn push(&self, batch: Batch) {
        if batch.len == 0 {
            return;
        }
        let n = batch.len as u64;
        let bytes = batch.bytes as u64;
        {
            let mut c = self.chunks.write();
            let start = self.rows.load(Ordering::Acquire);
            c.starts.push(start);
            c.batches.push(Arc::new(batch));
        }
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.rows.fetch_add(n, Ordering::Release);
        let mut st = self.status.lock();
        if st.first_rows.is_none() {
            st.first_rows = Some(self.started.elapsed());
        }
    }

    pub fn finish(&self, truncated: bool, cancelled: bool) {
        let mut st = self.status.lock();
        if st.finished {
            return;
        }
        st.finished = true;
        st.truncated = truncated;
        st.cancelled = cancelled;
        st.elapsed = Some(self.started.elapsed());
    }

    #[inline]
    pub fn row_count(&self) -> u64 {
        self.rows.load(Ordering::Acquire)
    }

    pub fn memory_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> ResultStatus {
        self.status.lock().clone()
    }

    pub fn is_finished(&self) -> bool {
        self.status.lock().finished
    }

    /// Every batch published so far. Cheap: clones a vector of `Arc`s.
    pub fn snapshot(&self) -> Snapshot {
        let c = self.chunks.read();
        let rows = c.batches.iter().map(|b| b.len as u64).sum();
        Snapshot { batches: c.batches.clone(), starts: c.starts.clone(), rows }
    }

    pub fn visible_columns(&self) -> impl Iterator<Item = (usize, &ColumnMeta)> {
        self.columns.iter().enumerate().filter(|(_, c)| !c.hidden)
    }
}

/// A consistent view of a result's rows at one moment.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub batches: Vec<Arc<Batch>>,
    pub starts: Vec<u64>,
    pub rows: u64,
}

impl Snapshot {
    /// Batch index and row within it.
    #[inline]
    pub fn locate(&self, row: u64) -> Option<(usize, usize)> {
        if row >= self.rows {
            return None;
        }
        let b = match self.starts.binary_search(&row) {
            Ok(i) => i,
            Err(i) => i - 1,
        };
        Some((b, (row - self.starts[b]) as usize))
    }

    #[inline]
    pub fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        match self.locate(row) {
            Some((b, r)) => self.batches[b].cell(r, col),
            None => Cell::Null,
        }
    }

    /// Calls `f(row_number, batch, row_in_batch)` for every row in order.
    pub fn for_each_row(&self, mut f: impl FnMut(u64, &Batch, usize)) {
        for (bi, b) in self.batches.iter().enumerate() {
            let start = self.starts[bi];
            for r in 0..b.len {
                f(start + r as u64, b, r);
            }
        }
    }

    pub fn row_values(&self, row: u64) -> Vec<Value> {
        match self.locate(row) {
            Some((b, r)) => {
                let batch = &self.batches[b];
                (0..batch.columns.len()).map(|c| batch.cell(r, c).to_value()).collect()
            }
            None => Vec::new(),
        }
    }

    /// Row numbers ordered by one column, NULLs last. Runs in parallel.
    pub fn sort_order(&self, col: usize, descending: bool) -> Vec<u32> {
        use rayon::prelude::*;
        use std::cmp::Ordering as O;

        #[derive(Clone, Copy)]
        enum Key<'a> {
            Null,
            Num(f64),
            Str(&'a str),
            Bytes(&'a [u8]),
        }
        let mut keys: Vec<(Key<'_>, u32)> = Vec::with_capacity(self.rows as usize);
        for (bi, b) in self.batches.iter().enumerate() {
            let start = self.starts[bi] as u32;
            let chunk = &b.columns[col];
            for r in 0..b.len {
                let k = match chunk.cell(r) {
                    Cell::Null => Key::Null,
                    Cell::Bool(v) => Key::Num(v as u8 as f64),
                    Cell::Int(v) => Key::Num(v as f64),
                    Cell::UInt(v) => Key::Num(v as f64),
                    Cell::Float(v) => Key::Num(v),
                    Cell::Text(s) => Key::Str(s),
                    Cell::Bytes(s) => Key::Bytes(s),
                };
                keys.push((k, start + r as u32));
            }
        }
        // Text that is entirely numeric (decimals, big integers) sorts as numbers.
        let numeric_text = keys.iter().all(|(k, _)| match k {
            Key::Str(s) => {
                let t = s.trim();
                !t.is_empty() && t.parse::<f64>().is_ok()
            }
            _ => true,
        }) && keys.iter().any(|(k, _)| matches!(k, Key::Str(_)));
        if numeric_text {
            for (k, _) in keys.iter_mut() {
                if let Key::Str(s) = *k {
                    *k = Key::Num(s.trim().parse::<f64>().unwrap_or(f64::NAN));
                }
            }
        }
        let cmp = |a: &Key<'_>, b: &Key<'_>| -> O {
            match (a, b) {
                (Key::Num(x), Key::Num(y)) => x.partial_cmp(y).unwrap_or(O::Equal),
                (Key::Str(x), Key::Str(y)) => natural_cmp(x, y),
                (Key::Bytes(x), Key::Bytes(y)) => x.cmp(y),
                (Key::Num(_), _) => O::Less,
                (_, Key::Num(_)) => O::Greater,
                (Key::Str(_), _) => O::Less,
                (_, Key::Str(_)) => O::Greater,
                _ => O::Equal,
            }
        };
        keys.par_sort_by(|(a, ia), (b, ib)| {
            let o = match (a, b) {
                (Key::Null, Key::Null) => O::Equal,
                (Key::Null, _) => return O::Greater,
                (_, Key::Null) => return O::Less,
                _ => {
                    let o = cmp(a, b);
                    if descending { o.reverse() } else { o }
                }
            };
            o.then(ia.cmp(ib))
        });
        keys.into_iter().map(|(_, i)| i).collect()
    }

    /// Row numbers whose cells (in `columns`, or all) contain `needle`, case-insensitively. Parallel.
    pub fn find_rows(&self, needle: &str, columns: Option<&[usize]>) -> Vec<u32> {
        use rayon::prelude::*;
        let needle_lower = needle.to_lowercase();
        let ascii = needle_lower.is_ascii();
        let finder = memchr::memmem::Finder::new(needle_lower.as_bytes());
        let parts: Vec<Vec<u32>> = self
            .batches
            .par_iter()
            .enumerate()
            .map(|(bi, b)| {
                let start = self.starts[bi] as u32;
                let cols: Vec<usize> = match columns {
                    Some(c) => c.to_vec(),
                    None => (0..b.columns.len()).collect(),
                };
                let mut out = Vec::new();
                let mut scratch = String::new();
                for r in 0..b.len {
                    let hit = cols.iter().any(|&c| {
                        let cell = b.cell(r, c);
                        match cell {
                            Cell::Null => false,
                            Cell::Text(s) => {
                                if ascii && s.is_ascii() {
                                    contains_ascii_ci(s.as_bytes(), needle_lower.as_bytes())
                                } else {
                                    s.to_lowercase().contains(&needle_lower)
                                }
                            }
                            other => {
                                scratch.clear();
                                scratch.push_str(&other.to_plain().to_lowercase());
                                finder.find(scratch.as_bytes()).is_some()
                            }
                        }
                    });
                    if hit {
                        out.push(start + r as u32);
                    }
                }
                out
            })
            .collect();
        parts.into_iter().flatten().collect()
    }
}

fn contains_ascii_ci(hay: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if hay.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let first_up = first.to_ascii_uppercase();
    let mut i = 0;
    while i + needle_lower.len() <= hay.len() {
        // Jump to the next possible first byte.
        match memchr::memchr2(first, first_up, &hay[i..=hay.len() - needle_lower.len()]) {
            None => return false,
            Some(p) => i += p,
        }
        if hay[i..i + needle_lower.len()].iter().zip(needle_lower).all(|(a, b)| a.to_ascii_lowercase() == *b) {
            return true;
        }
        i += 1;
    }
    false
}

/// Compares strings so that `a2` sorts before `a10`.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    // Plain comparison is right for almost everything and much faster; only digits need care.
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < ab.len() && j < bb.len() {
        let (ca, cb) = (ab[i], bb[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let si = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let na = a[si..i].trim_start_matches('0');
            let nb = b[sj..j].trim_start_matches('0');
            let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if o != std::cmp::Ordering::Equal {
                return o;
            }
        } else {
            let o = ca.cmp(&cb);
            if o != std::cmp::Ordering::Equal {
                return o;
            }
            i += 1;
            j += 1;
        }
    }
    (ab.len() - i).cmp(&(bb.len() - j))
}

// ---------------------------------------------------------------------------------------------------------
// Runs: what a driver writes into while executing
// ---------------------------------------------------------------------------------------------------------

/// What one statement produced.
#[derive(Debug, Clone)]
pub enum Outcome {
    Rows(Arc<ResultSet>),
    /// A statement without rows: DDL, DML, SET...
    Done {
        statement: String,
        affected: Option<u64>,
        message: Option<String>,
        elapsed: Duration,
    },
    Error {
        statement: String,
        error: String,
        position: Option<usize>,
        elapsed: Duration,
    },
}

impl Outcome {
    pub fn statement(&self) -> &str {
        match self {
            Outcome::Rows(r) => &r.statement,
            Outcome::Done { statement, .. } | Outcome::Error { statement, .. } => statement,
        }
    }
}

type Waker = Arc<dyn Fn() + Send + Sync>;

/// Everything one run (one press of Run) produces, shared between the driver task and the UI.
pub struct Run {
    outcomes: Mutex<Vec<Outcome>>,
    notices: Mutex<Vec<String>>,
    generation: AtomicU64,
    done: AtomicBool,
    pub cancel: CancellationToken,
    pub started: Instant,
    finished_at: Mutex<Option<Duration>>,
    waker: Option<Waker>,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run").field("outcomes", &self.outcomes.lock().len()).field("done", &self.is_done()).finish()
    }
}

impl Default for Run {
    fn default() -> Self {
        Run::new(None)
    }
}

impl Run {
    /// `waker` is called (from any thread) whenever there is something new to show.
    pub fn new(waker: Option<Waker>) -> Self {
        Run {
            outcomes: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            generation: AtomicU64::new(0),
            done: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            started: Instant::now(),
            finished_at: Mutex::new(None),
            waker,
        }
    }

    pub fn notify(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        if let Some(w) = &self.waker {
            w();
        }
    }

    /// Changes whenever outcomes, rows or notices change.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn outcomes(&self) -> Vec<Outcome> {
        self.outcomes.lock().clone()
    }

    pub fn outcome_count(&self) -> usize {
        self.outcomes.lock().len()
    }

    pub fn push_outcome(&self, o: Outcome) {
        self.outcomes.lock().push(o);
        self.notify();
    }

    pub fn notices(&self) -> Vec<String> {
        self.notices.lock().clone()
    }

    pub fn push_notice(&self, n: impl Into<String>) {
        self.notices.lock().push(n.into());
        self.notify();
    }

    pub fn finish(&self) {
        *self.finished_at.lock() = Some(self.started.elapsed());
        // Rows still streaming when the run ends were cancelled.
        let cancelled = self.cancel.is_cancelled();
        for o in self.outcomes.lock().iter() {
            if let Outcome::Rows(rs) = o {
                rs.finish(false, cancelled);
            }
        }
        self.done.store(true, Ordering::Release);
        self.notify();
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub fn elapsed(&self) -> Duration {
        self.finished_at.lock().unwrap_or_else(|| self.started.elapsed())
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Handed to [`crate::Driver::execute`]: where a statement's results go, and the limits that apply.
#[derive(Clone)]
pub struct ExecContext {
    pub run: Arc<Run>,
    pub statement: String,
    /// Stop reading after this many rows of any one result.
    pub max_rows: Option<u64>,
    /// Refuse writes for this statement where the database can enforce it.
    pub read_only: bool,
}

impl ExecContext {
    pub fn new(run: Arc<Run>, statement: impl Into<String>) -> Self {
        ExecContext { run, statement: statement.into(), max_rows: None, read_only: false }
    }

    pub fn is_cancelled(&self) -> bool {
        self.run.is_cancelled()
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.run.cancel
    }

    /// Starts a result with rows. Write rows with the returned writer.
    pub fn rows(&self, columns: Vec<ColumnMeta>) -> RowWriter {
        let rs = Arc::new(ResultSet::new(self.statement.clone(), columns));
        self.run.push_outcome(Outcome::Rows(rs.clone()));
        RowWriter::new(rs, self.run.clone(), self.max_rows)
    }

    /// Records a statement that returned no rows.
    pub fn done(&self, affected: Option<u64>, message: Option<String>, elapsed: Duration) {
        self.run.push_outcome(Outcome::Done { statement: self.statement.clone(), affected, message, elapsed });
    }

    pub fn notice(&self, msg: impl Into<String>) {
        self.run.push_notice(msg);
    }
}

/// Streams rows into a [`ResultSet`], publishing batches as they fill.
pub struct RowWriter {
    rs: Arc<ResultSet>,
    run: Arc<Run>,
    builder: BatchBuilder,
    limit: Option<u64>,
    written: u64,
    flush_at: usize,
    last_flush: Instant,
    finished: bool,
}

const FIRST_FLUSH: usize = 256;
const MAX_BATCH: usize = 32 * 1024;
const MAX_BATCH_BYTES_HINT: usize = 16 << 20;

impl RowWriter {
    fn new(rs: Arc<ResultSet>, run: Arc<Run>, limit: Option<u64>) -> Self {
        let builder = BatchBuilder::new(&rs.columns);
        RowWriter {
            rs,
            run,
            builder,
            limit,
            written: 0,
            flush_at: FIRST_FLUSH,
            last_flush: Instant::now(),
            finished: false,
        }
    }

    pub fn result(&self) -> &Arc<ResultSet> {
        &self.rs
    }

    pub fn columns(&self) -> &[ColumnMeta] {
        &self.rs.columns
    }

    /// The builder for column `i` of the current row: call one `push_*` on it per row.
    #[inline]
    pub fn col(&mut self, i: usize) -> &mut ColumnBuilder {
        self.builder.col(i)
    }

    /// Rows written so far.
    pub fn rows(&self) -> u64 {
        self.written
    }

    /// Whether the limit has been reached: no more rows will be accepted.
    pub fn is_full(&self) -> bool {
        self.limit.is_some_and(|l| self.written >= l)
    }

    /// Completes a row. Returns `false` when the reader should stop: the row limit is reached or the run
    /// was cancelled.
    #[inline]
    pub fn end_row(&mut self) -> bool {
        self.builder.end_row();
        self.written += 1;
        let n = self.builder.rows();
        if n >= self.flush_at || (n & 1023 == 0 && self.last_flush.elapsed() > Duration::from_millis(120)) {
            self.flush();
        }
        if self.is_full() {
            return false;
        }
        // Checking the token is an atomic load; do it every 256 rows.
        !(self.written & 255 == 0 && self.run.is_cancelled())
    }

    /// Publishes the rows built so far.
    pub fn flush(&mut self) {
        if self.builder.rows() == 0 {
            return;
        }
        let batch = self.builder.take();
        // Grow batches as the result grows: small ones paint quickly, big ones cost less overhead.
        let per_row = batch.bytes / batch.len.max(1);
        self.rs.push(batch);
        self.flush_at = (self.flush_at * 4).min(MAX_BATCH).min((MAX_BATCH_BYTES_HINT / per_row.max(1)).max(1024));
        self.last_flush = Instant::now();
        self.run.notify();
    }

    /// Publishes the remaining rows and marks the result finished. `more` says the server had rows left
    /// when reading stopped at the limit.
    pub fn finish(mut self, more: bool) {
        self.flush();
        let cancelled = self.run.is_cancelled() && !self.is_full();
        self.rs.finish(more || (self.is_full() && more), cancelled);
        self.finished = true;
        self.run.notify();
    }
}

impl Drop for RowWriter {
    fn drop(&mut self) {
        if !self.finished {
            self.flush();
            self.rs.finish(false, self.run.is_cancelled());
            self.run.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> Vec<ColumnMeta> {
        vec![
            ColumnMeta::new("id", "int", ValueKind::Int),
            ColumnMeta::new("name", "text", ValueKind::Text),
            ColumnMeta::new("score", "float8", ValueKind::Float),
        ]
    }

    #[test]
    fn writes_and_reads_rows() {
        let run = Arc::new(Run::default());
        let ctx = ExecContext::new(run.clone(), "select");
        let mut w = ctx.rows(meta());
        for i in 0..10_000i64 {
            w.col(0).push_i64(i);
            if i % 3 == 0 {
                w.col(1).push_null();
            } else {
                w.col(1).push_str(&format!("name {i}"));
            }
            w.col(2).push_f64(i as f64 / 2.0);
            assert!(w.end_row());
        }
        let rs = w.result().clone();
        w.finish(false);
        let snap = rs.snapshot();
        assert_eq!(snap.rows, 10_000);
        assert!(snap.batches.len() > 1);
        assert_eq!(snap.cell(0, 1), Cell::Null);
        assert_eq!(snap.cell(7_001, 1), Cell::Text("name 7001"));
        assert_eq!(snap.cell(9_999, 0), Cell::Int(9_999));
        assert_eq!(snap.cell(5, 2), Cell::Float(2.5));
        assert!(rs.is_finished());
    }

    #[test]
    fn limit_stops_writer() {
        let run = Arc::new(Run::default());
        let mut ctx = ExecContext::new(run, "select");
        ctx.max_rows = Some(10);
        let mut w = ctx.rows(meta());
        let mut n = 0;
        loop {
            w.col(0).push_i64(n);
            n += 1;
            if !w.end_row() {
                break;
            }
        }
        assert_eq!(n, 10);
        let rs = w.result().clone();
        w.finish(true);
        assert!(rs.status().truncated);
    }

    #[test]
    fn auto_columns_settle_and_mix() {
        let mut b = BatchBuilder::with_storage(&[Storage::Auto]);
        b.col(0).push_null();
        b.end_row();
        b.col(0).push_i64(5);
        b.end_row();
        b.col(0).push_str("five");
        b.end_row();
        let batch = b.take();
        assert_eq!(batch.cell(0, 0), Cell::Null);
        assert_eq!(batch.cell(1, 0), Cell::Int(5));
        assert_eq!(batch.cell(2, 0), Cell::Text("five"));
    }

    #[test]
    fn text_column_takes_integers_as_text() {
        let mut b = BatchBuilder::with_storage(&[Storage::Text]);
        b.col(0).push_i64(-42);
        b.end_row();
        let batch = b.take();
        assert_eq!(batch.cell(0, 0), Cell::Text("-42"));
    }

    #[test]
    fn sorts_and_finds() {
        let rs = ResultSet::from_rows(
            "q",
            vec![ColumnMeta::text("v")],
            vec![vec!["b10".into()], vec![Value::Null], vec!["b2".into()], vec!["A".into()]],
        );
        let snap = rs.snapshot();
        assert_eq!(snap.sort_order(0, false), vec![3, 2, 0, 1]);
        assert_eq!(snap.sort_order(0, true), vec![0, 2, 3, 1]);
        assert_eq!(snap.find_rows("B1", None), vec![0]);
    }

    #[test]
    fn numeric_text_sorts_numerically() {
        let rs = ResultSet::from_rows(
            "q",
            vec![ColumnMeta::new("v", "numeric", ValueKind::Decimal)],
            vec![vec!["10.5".into()], vec!["9".into()], vec!["-1".into()]],
        );
        assert_eq!(rs.snapshot().sort_order(0, false), vec![2, 1, 0]);
    }
}
