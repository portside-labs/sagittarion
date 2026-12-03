//! Decoding the helper's values: straight into a [`RowWriter`] for results (no intermediate values per
//! cell), or into owned [`Value`]s for metadata queries.
//!
//! Integers, floats, text and null are plain JSON. Blobs are `{"$b": base64, "n": size}`, with `"t": true`
//! when only a preview was sent. Infinite floats are `{"$f": "inf"}`.

use std::fmt;

use base64::Engine;
use sag_core::{ColumnBuilder, RowWriter, Value};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// serde_json's map key for numbers when its `arbitrary_precision` feature is on somewhere in the build.
const NUMBER_TOKEN: &str = "$serde_json::private::Number";

/// What happened while writing rows.
#[derive(Debug, Default)]
pub struct RowsState {
    /// The writer refused more rows (limit or cancel).
    pub stopped: bool,
    /// Blobs that arrived as a preview only.
    pub truncated_blobs: u64,
}

/// A JSON array of rows, each an array of cells, written into `writer`.
pub struct RowsSeed<'a> {
    pub writer: &'a mut RowWriter,
    /// Per column: whether 0/1 integers are booleans (declared BOOLEAN).
    pub bool_cols: &'a [bool],
    pub state: &'a mut RowsState,
}

impl<'de> DeserializeSeed<'de> for RowsSeed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for RowsSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of rows")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        loop {
            if self.state.stopped {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                return Ok(());
            }
            let row = RowSeed {
                writer: &mut *self.writer,
                bool_cols: self.bool_cols,
                truncated: &mut self.state.truncated_blobs,
            };
            if seq.next_element_seed(row)?.is_none() {
                return Ok(());
            }
            if !self.writer.end_row() {
                self.state.stopped = true;
            }
        }
    }
}

struct RowSeed<'a> {
    writer: &'a mut RowWriter,
    bool_cols: &'a [bool],
    truncated: &'a mut u64,
}

impl<'de> DeserializeSeed<'de> for RowSeed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for RowSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a row")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let n = self.bool_cols.len();
        let mut i = 0;
        while i < n {
            let cell =
                CellSeed { col: self.writer.col(i), as_bool: self.bool_cols[i], truncated: &mut *self.truncated };
            if seq.next_element_seed(cell)?.is_none() {
                break;
            }
            i += 1;
        }
        // A short row (should not happen): fill with nulls. Extra cells are skipped.
        for j in i..n {
            self.writer.col(j).push_null();
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct CellSeed<'a> {
    col: &'a mut ColumnBuilder,
    as_bool: bool,
    truncated: &'a mut u64,
}

impl<'de> DeserializeSeed<'de> for CellSeed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl CellSeed<'_> {
    fn int(self, v: i64) {
        if self.as_bool && (v == 0 || v == 1) {
            self.col.push_bool(v == 1);
        } else {
            self.col.push_i64(v);
        }
    }
}

impl<'de> Visitor<'de> for CellSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a cell value")
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        self.col.push_null();
        Ok(())
    }
    fn visit_none<E>(self) -> Result<(), E> {
        self.col.push_null();
        Ok(())
    }
    fn visit_bool<E>(self, v: bool) -> Result<(), E> {
        self.col.push_bool(v);
        Ok(())
    }
    fn visit_i64<E>(self, v: i64) -> Result<(), E> {
        self.int(v);
        Ok(())
    }
    fn visit_u64<E>(self, v: u64) -> Result<(), E> {
        match i64::try_from(v) {
            Ok(i) => self.int(i),
            Err(_) => self.col.push_u64(v),
        }
        Ok(())
    }
    fn visit_f64<E>(self, v: f64) -> Result<(), E> {
        self.col.push_f64(v);
        Ok(())
    }
    fn visit_str<E>(self, v: &str) -> Result<(), E> {
        self.col.push_str(v);
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
        let (v, truncated) = tagged(map)?;
        if truncated {
            *self.truncated += 1;
        }
        match v {
            Value::Int(i) => self.int(i),
            other => self.col.push_value(other),
        }
        Ok(())
    }
}

/// A tagged value (blob, infinite float, or an `arbitrary_precision` number).
fn tagged<'de, A: MapAccess<'de>>(mut map: A) -> Result<(Value, bool), A::Error> {
    let mut b64: Option<String> = None;
    let mut float: Option<String> = None;
    let mut truncated = false;
    while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
        match k.as_ref() {
            "$b" => b64 = Some(map.next_value()?),
            "$f" => float = Some(map.next_value()?),
            "t" => truncated = map.next_value()?,
            NUMBER_TOKEN => {
                let s: String = map.next_value()?;
                let v = match s.parse::<i64>() {
                    Ok(i) => Value::Int(i),
                    Err(_) => match s.parse::<u64>() {
                        Ok(u) => Value::UInt(u),
                        Err(_) => Value::Float(s.parse().map_err(de::Error::custom)?),
                    },
                };
                return Ok((v, false));
            }
            _ => {
                map.next_value::<IgnoredAny>()?;
            }
        }
    }
    if let Some(b) = b64 {
        let bytes = base64::engine::general_purpose::STANDARD.decode(b.as_bytes()).map_err(de::Error::custom)?;
        return Ok((Value::Bytes(bytes), truncated));
    }
    if let Some(f) = float {
        let v = match f.as_str() {
            "inf" => f64::INFINITY,
            "-inf" => f64::NEG_INFINITY,
            "nan" => f64::NAN,
            other => other.parse().map_err(de::Error::custom)?,
        };
        return Ok((Value::Float(v), false));
    }
    Err(de::Error::custom("unknown tagged value"))
}

/// One owned value (metadata queries).
pub struct OwnedValue(pub Value);

impl<'de> serde::Deserialize<'de> for OwnedValue {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(OwnedVisitor)
    }
}

struct OwnedVisitor;

impl<'de> Visitor<'de> for OwnedVisitor {
    type Value = OwnedValue;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a value")
    }
    fn visit_unit<E>(self) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Null))
    }
    fn visit_none<E>(self) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Null))
    }
    fn visit_bool<E>(self, v: bool) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Bool(v)))
    }
    fn visit_i64<E>(self, v: i64) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Int(v)))
    }
    fn visit_u64<E>(self, v: u64) -> Result<OwnedValue, E> {
        Ok(OwnedValue(i64::try_from(v).map(Value::Int).unwrap_or(Value::UInt(v))))
    }
    fn visit_f64<E>(self, v: f64) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Float(v)))
    }
    fn visit_str<E>(self, v: &str) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Text(v.to_string())))
    }
    fn visit_string<E>(self, v: String) -> Result<OwnedValue, E> {
        Ok(OwnedValue(Value::Text(v)))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<OwnedValue, A::Error> {
        Ok(OwnedValue(tagged(map)?.0))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sag_core::{ColumnMeta, ExecContext, Outcome, Run, ValueKind};

    use super::*;

    fn write(
        json: &str,
        meta: Vec<ColumnMeta>,
        bools: &[bool],
        limit: Option<u64>,
    ) -> (Vec<Vec<Value>>, RowsState, bool) {
        let run = Arc::new(Run::default());
        let mut ctx = ExecContext::new(run.clone(), "q");
        ctx.max_rows = limit;
        let mut w = ctx.rows(meta);
        let mut st = RowsState::default();
        let mut de = serde_json::Deserializer::from_str(json);
        RowsSeed { writer: &mut w, bool_cols: bools, state: &mut st }.deserialize(&mut de).unwrap();
        w.finish(false);
        let Outcome::Rows(rs) = run.outcomes().remove(0) else { panic!() };
        let snap = rs.snapshot();
        let rows = (0..snap.rows).map(|r| snap.row_values(r)).collect();
        let stopped = st.stopped;
        (rows, st, stopped)
    }

    #[test]
    fn cells_are_written_natively() {
        let meta = vec![
            ColumnMeta::new("i", "INTEGER", ValueKind::Int),
            ColumnMeta::new("f", "REAL", ValueKind::Float),
            ColumnMeta::new("t", "TEXT", ValueKind::Text),
            ColumnMeta::new("b", "BLOB", ValueKind::Binary),
            ColumnMeta::new("ok", "BOOLEAN", ValueKind::Bool),
        ];
        let json = r#"[
            [9223372036854775807, 2.0, "hé\"llo", {"$b":"AAEC","n":3}, 1],
            [-9223372036854775808, {"$f":"-inf"}, null, {"$b":"AAE=","n":2000000,"t":true}, 0],
            [null, 1e300, "x", null, 7]
        ]"#;
        let (rows, st, _) = write(json, meta, &[false, false, false, false, true], None);
        assert_eq!(rows[0][0], Value::Int(i64::MAX));
        assert_eq!(rows[0][1], Value::Float(2.0));
        assert_eq!(rows[0][2], Value::Text("hé\"llo".into()));
        assert_eq!(rows[0][3], Value::Bytes(vec![0, 1, 2]));
        assert_eq!(rows[0][4], Value::Bool(true));
        assert_eq!(rows[1][0], Value::Int(i64::MIN));
        assert_eq!(rows[1][1], Value::Float(f64::NEG_INFINITY));
        assert_eq!(rows[1][2], Value::Null);
        assert_eq!(rows[1][3], Value::Bytes(vec![0, 1]));
        assert_eq!(rows[1][4], Value::Bool(false));
        assert_eq!(rows[2][1], Value::Float(1e300));
        // Not 0/1 in a boolean column: kept as the integer.
        assert_eq!(rows[2][4], Value::Int(7));
        assert_eq!(st.truncated_blobs, 1);
    }

    #[test]
    fn limit_stops_and_skips_the_rest() {
        let meta = vec![ColumnMeta::new("i", "", ValueKind::Int)];
        let (rows, _, stopped) = write("[[1],[2],[3],[4]]", meta.clone(), &[false], Some(2));
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        assert!(stopped);
        // Short and long rows.
        let meta2 = vec![ColumnMeta::new("a", "", ValueKind::Int), ColumnMeta::new("b", "", ValueKind::Int)];
        let (rows, _, _) = write("[[1],[2,3,4]]", meta2, &[false, false], None);
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Null], vec![Value::Int(2), Value::Int(3)]]);
    }

    #[test]
    fn owned_values() {
        let v: Vec<Vec<OwnedValue>> =
            serde_json::from_str(r#"[[1,-2,1.5,"s",null,{"$b":"/w==","n":1},{"$f":"inf"}]]"#).unwrap();
        let v: Vec<Value> = v.into_iter().next().unwrap().into_iter().map(|o| o.0).collect();
        assert_eq!(
            v,
            vec![
                Value::Int(1),
                Value::Int(-2),
                Value::Float(1.5),
                Value::Text("s".into()),
                Value::Null,
                Value::Bytes(vec![255]),
                Value::Float(f64::INFINITY)
            ]
        );
    }
}
