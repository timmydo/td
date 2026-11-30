//! Row values (DESIGN.md §9).
//!
//! A row of format f holds the fields added at or before f, a prefix of
//! the table's non-key columns: `format:u16`, a null bitmap of one bit
//! per stored field, the fixed-width fields at fixed offsets, a `u16`
//! end offset per variable field counted from the start of the
//! variable bytes, then those bytes. Integers are little endian.

use crate::bytes::{array, put, put_u16, u16_at};
use crate::error::Error;
use crate::types::{self, Column, Type, Value, BLOB_ID, TABLE_COLUMNS};

/// The longest row value.
pub const ROW_MAX: usize = 65_536;

fn corrupt(what: &'static str) -> Error {
    Error::corrupt(what, crate::error::Corrupt::NO_BLOCK)
}

/// A non-key column of a table: the format that added it, and the value
/// a row of an older format reads for it. A field without a default has
/// been stored by every format a row can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    pub column: Column,
    pub since: u16,
    pub default: Option<Value<'a>>,
}

impl<'a> Field<'a> {
    /// A field every format stores.
    pub const fn new(column: Column) -> Self {
        Self {
            column,
            since: 0,
            default: None,
        }
    }

    /// A field format `since` added, read as `default` before it.
    pub const fn added(column: Column, since: u16, default: Value<'a>) -> Self {
        Self {
            column,
            since,
            default: Some(default),
        }
    }
}

/// Where each stored field lives in a row.
#[derive(Clone, Copy, Debug)]
struct Layout {
    /// A fixed field's offset, or a variable field's end-offset slot.
    at: [u32; TABLE_COLUMNS],
    /// The first end-offset slot.
    slots: usize,
    /// The start of the variable bytes.
    var: usize,
}

fn layout(fields: &[Field<'_>]) -> Option<Layout> {
    let mut at = [0u32; TABLE_COLUMNS];
    let mut cursor = fields.len().div_ceil(8).checked_add(2)?;
    let mut vars = 0usize;
    for (field, slot) in fields.iter().zip(&mut at) {
        match field.column.ty.fixed_width() {
            Some(w) => {
                *slot = u32::try_from(cursor).ok()?;
                cursor = cursor.checked_add(w)?;
            }
            None => vars = vars.checked_add(1)?,
        }
    }
    let slots = cursor;
    for (field, slot) in fields.iter().zip(&mut at) {
        if field.column.ty.fixed_width().is_none() {
            *slot = u32::try_from(cursor).ok()?;
            cursor = cursor.checked_add(2)?;
        }
    }
    (fields.len() <= TABLE_COLUMNS).then_some(Layout {
        at,
        slots,
        var: cursor,
    })
}

/// The row format of a table's non-key columns.
#[derive(Clone, Copy, Debug)]
pub struct RowSchema<'a> {
    format: u16,
    fields: &'a [Field<'a>],
}

impl<'a> RowSchema<'a> {
    /// Refuses more than [`TABLE_COLUMNS`] fields, a bad type bound, a
    /// field added after `format` or before the field ahead of it, and
    /// a default its column cannot hold.
    pub fn new(format: u16, fields: &'a [Field<'a>]) -> Result<Self, Error> {
        if fields.len() > TABLE_COLUMNS {
            return Err(Error::Invalid("too many columns"));
        }
        let mut since = 0;
        for field in fields {
            field.column.ty.validate()?;
            if field.since < since || field.since > format {
                return Err(Error::Invalid("field format"));
            }
            // Rows of earlier formats lack a later field; they read its
            // default, so one is required.
            if field.since > 0 && field.default.is_none() {
                return Err(Error::Invalid("added field without a default"));
            }
            since = field.since;
            if let Some(default) = field.default {
                default.check(field.column)?;
            }
        }
        Ok(Self { format, fields })
    }

    /// The format new rows are written in.
    pub fn format(&self) -> u16 {
        self.format
    }

    pub fn fields(&self) -> &'a [Field<'a>] {
        self.fields
    }

    /// The longest row the fields can encode to, from declared bounds.
    pub fn max_len(&self) -> usize {
        let fields = self.fields.iter().fold(0usize, |sum, f| {
            let len = match f.column.ty {
                Type::VarBytes(max) | Type::Text(max) => usize::from(max).saturating_add(2),
                ty => ty.fixed_width().unwrap_or(0),
            };
            sum.saturating_add(len)
        });
        fields
            .saturating_add(2)
            .saturating_add(self.fields.len().div_ceil(8))
    }

    /// Encode one value per field into `out` in the current format,
    /// returning its length. Refuses a value its column cannot hold and
    /// a row over [`ROW_MAX`].
    pub fn encode(&self, values: &[Value<'_>], out: &mut [u8]) -> Result<usize, Error> {
        if values.len() != self.fields.len() {
            return Err(Error::Invalid("row value count"));
        }
        let mut var_len = 0usize;
        for (field, value) in self.fields.iter().zip(values) {
            value.check(field.column)?;
            if field.column.ty.fixed_width().is_none() {
                var_len = var_len.saturating_add(var_bytes(*value).len());
            }
        }
        let layout = layout(self.fields).ok_or(Error::Invalid("too many columns"))?;
        let total = layout
            .var
            .checked_add(var_len)
            .filter(|&n| n <= ROW_MAX)
            .ok_or(Error::Invalid("row too long"))?;
        let dst = out
            .get_mut(..total)
            .ok_or(Error::Invalid("row buffer too small"))?;
        dst.fill(0);
        self.write(&layout, values, dst)
            .ok_or(Error::Invalid("row layout"))?;
        Ok(total)
    }

    fn write(&self, layout: &Layout, values: &[Value<'_>], dst: &mut [u8]) -> Option<()> {
        put_u16(dst, 0, self.format)?;
        let mut end = 0usize;
        let fields = self.fields.iter().zip(values).zip(layout.at);
        for (i, ((field, value), at)) in fields.enumerate() {
            let at = usize::try_from(at).ok()?;
            if value.is_null() {
                *dst.get_mut(2usize.checked_add(i / 8)?)? |= 1 << (i % 8);
            }
            match field.column.ty.fixed_width() {
                Some(w) => put_fixed(dst, at, w, *value)?,
                None => {
                    let bytes = var_bytes(*value);
                    put(dst, layout.var.checked_add(end)?, bytes)?;
                    end = end.checked_add(bytes.len())?;
                    put_u16(dst, at, u16::try_from(end).ok()?)?;
                }
            }
        }
        Some(())
    }

    /// Decode and validate a row of this or an older format. The values
    /// borrow `row` and the fields' defaults.
    pub fn decode<'r>(&self, row: &'r [u8]) -> Result<Row<'r>, Error>
    where
        'a: 'r,
    {
        if row.len() > ROW_MAX {
            return Err(corrupt("row length"));
        }
        let format = u16_at(row, 0).ok_or(corrupt("row length"))?;
        if format > self.format {
            return Err(corrupt("row format"));
        }
        let stored = self.fields.iter().take_while(|f| f.since <= format).count();
        let absent = self.fields.get(stored..).unwrap_or_default();
        if absent.iter().any(|f| f.default.is_none()) {
            return Err(corrupt("row format"));
        }
        let held = self.fields.get(..stored).unwrap_or_default();
        let layout = layout(held).ok_or(corrupt("row format"))?;
        let var_len = row
            .len()
            .checked_sub(layout.var)
            .ok_or(corrupt("row length"))?;
        let r = Row {
            bytes: row,
            fields: self.fields,
            format,
            stored,
            layout,
        };
        r.validate(var_len)?;
        Ok(r)
    }
}

fn var_bytes<'v>(value: Value<'v>) -> &'v [u8] {
    match value {
        Value::Bytes(b) => b,
        Value::Text(s) => s.as_bytes(),
        _ => &[],
    }
}

fn put_fixed(dst: &mut [u8], at: usize, width: usize, value: Value<'_>) -> Option<()> {
    let le = match value {
        Value::Null => return Some(()),
        Value::Bool(b) => u64::from(b).to_le_bytes(),
        Value::Uint(v) => v.to_le_bytes(),
        Value::Int(v) | Value::Time(v) => v.to_le_bytes(),
        Value::Bytes(b) => return put(dst, at, b),
        Value::Blob(b) => return put(dst, at, b),
        Value::Text(_) => return None,
    };
    put(dst, at, le.get(..width)?)
}

fn fixed(ty: Type, b: &[u8]) -> Option<Value<'_>> {
    Some(match ty {
        Type::Bool => match b {
            [0] => Value::Bool(false),
            [1] => Value::Bool(true),
            _ => return None,
        },
        Type::U8 => Value::Uint(u64::from(u8::from_le_bytes(array(b, 0)?))),
        Type::U16 => Value::Uint(u64::from(u16::from_le_bytes(array(b, 0)?))),
        Type::U32 => Value::Uint(u64::from(u32::from_le_bytes(array(b, 0)?))),
        Type::U64 => Value::Uint(u64::from_le_bytes(array(b, 0)?)),
        Type::I64 => Value::Int(i64::from_le_bytes(array(b, 0)?)),
        Type::Time => Value::Time(i64::from_le_bytes(array(b, 0)?)),
        Type::Bytes(_) => Value::Bytes(b),
        Type::Blob => Value::Blob(<&[u8; BLOB_ID]>::try_from(b).ok()?),
        Type::VarBytes(_) | Type::Text(_) => return None,
    })
}

fn variable(ty: Type, b: &[u8]) -> Option<Value<'_>> {
    match ty {
        Type::VarBytes(max) if b.len() <= usize::from(max) => Some(Value::Bytes(b)),
        Type::Text(max) => types::text(b, max).map(Value::Text),
        _ => None,
    }
}

/// A validated row.
#[derive(Clone, Copy, Debug)]
pub struct Row<'r> {
    bytes: &'r [u8],
    fields: &'r [Field<'r>],
    format: u16,
    stored: usize,
    layout: Layout,
}

impl<'r> Row<'r> {
    /// The format the row was written in.
    pub fn format(&self) -> u16 {
        self.format
    }

    /// How many leading fields the row stores; the rest read defaults.
    pub fn stored(&self) -> usize {
        self.stored
    }

    /// The field count of the schema it was read with.
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Field `i`'s value.
    pub fn get(&self, i: usize) -> Result<Value<'r>, Error> {
        let field = self.fields.get(i).ok_or(Error::Invalid("column index"))?;
        if i >= self.stored {
            return field.default.ok_or(corrupt("row format"));
        }
        let (bytes, fixed_width) = self.span(i, field)?;
        if self.null(i)? {
            return Ok(Value::Null);
        }
        let value = if fixed_width {
            fixed(field.column.ty, bytes)
        } else {
            variable(field.column.ty, bytes)
        };
        value.ok_or(corrupt("row value"))
    }

    fn null(&self, i: usize) -> Result<bool, Error> {
        let byte = self
            .bytes
            .get(i / 8 + 2)
            .ok_or(corrupt("row null bitmap"))?;
        Ok(byte & (1 << (i % 8)) != 0)
    }

    /// Field `i`'s bytes and whether it is fixed-width.
    fn span(&self, i: usize, field: &Field<'_>) -> Result<(&'r [u8], bool), Error> {
        let at = self
            .layout
            .at
            .get(i)
            .and_then(|&at| usize::try_from(at).ok())
            .ok_or(corrupt("row layout"))?;
        let bytes = match field.column.ty.fixed_width() {
            Some(w) => (
                at.checked_add(w).and_then(|end| self.bytes.get(at..end)),
                true,
            ),
            None => {
                let end = u16_at(self.bytes, at).map(usize::from);
                let start = if at == self.layout.slots {
                    Some(0)
                } else {
                    at.checked_sub(2)
                        .and_then(|p| u16_at(self.bytes, p))
                        .map(usize::from)
                };
                let var = self.layout.var;
                let range = start
                    .zip(end)
                    .filter(|(s, e)| s <= e)
                    .and_then(|(s, e)| Some(var.checked_add(s)?..var.checked_add(e)?));
                (range.and_then(|r| self.bytes.get(r)), false)
            }
        };
        match bytes {
            (Some(b), fixed) => Ok((b, fixed)),
            (None, _) => Err(corrupt("row offsets")),
        }
    }

    /// Check every byte: a valid row re-encodes to exactly its bytes.
    fn validate(&self, var_len: usize) -> Result<(), Error> {
        let bitmap = self
            .bytes
            .get(2..self.stored.div_ceil(8) + 2)
            .ok_or(corrupt("row null bitmap"))?;
        let mut end = 0usize;
        for (i, field) in self.fields.iter().take(self.stored).enumerate() {
            let (bytes, fixed) = self.span(i, field)?;
            if self.null(i)? {
                let zero = if fixed {
                    bytes.iter().all(|&b| b == 0)
                } else {
                    bytes.is_empty()
                };
                if !field.column.nullable || !zero {
                    return Err(corrupt("row null"));
                }
            } else {
                self.get(i)?;
            }
            if !fixed {
                end = end.saturating_add(bytes.len());
            }
        }
        // Bits past the stored fields are clear.
        let used = self.stored % 8;
        if used != 0 && bitmap.last().is_some_and(|&b| b >> used != 0) {
            return Err(corrupt("row null bitmap"));
        }
        if end != var_len {
            return Err(corrupt("row length"));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::sim::Rng;
    use crate::types::gen::{random_column, random_value, values, Owned};

    fn random_fields(rng: &mut Rng, n: usize) -> Vec<Field<'static>> {
        (0..n).map(|_| Field::new(random_column(rng))).collect()
    }

    fn encode(schema: &RowSchema<'_>, owned: &[Owned]) -> Vec<u8> {
        let mut out = vec![0u8; ROW_MAX];
        let n = schema.encode(&values(owned), &mut out).unwrap();
        out.truncate(n);
        out
    }

    fn read_all<'r>(row: &Row<'r>) -> Vec<Value<'r>> {
        (0..row.len()).map(|i| row.get(i).unwrap()).collect()
    }

    #[test]
    fn round_trip() {
        let mut rng = Rng::new(0x726f77);
        for _ in 0..3000 {
            let n = rng.below(TABLE_COLUMNS as u64 + 1) as usize;
            let fields = random_fields(&mut rng, n);
            let schema = RowSchema::new(3, &fields).unwrap();
            let owned: Vec<Owned> = fields
                .iter()
                .map(|f| random_value(&mut rng, f.column))
                .collect();
            let bytes = encode(&schema, &owned);
            assert!(bytes.len() <= schema.max_len());
            assert_eq!(u16_at(&bytes, 0), Some(3));
            let row = schema.decode(&bytes).unwrap();
            assert_eq!(row.format(), 3);
            assert_eq!(row.stored(), n);
            assert_eq!(read_all(&row), values(&owned));
            assert!(row.get(n).is_err());
        }
    }

    #[test]
    fn worst_case_is_a_tight_bound() {
        let fields = [
            Field::new(Column::new(Type::Text(300))),
            Field::new(Column::new(Type::VarBytes(200)).or_null()),
            Field::new(Column::new(Type::U16)),
            Field::new(Column::new(Type::Blob).or_null()),
            Field::new(Column::new(Type::Bytes(7))),
            Field::new(Column::new(Type::Bool)),
            Field::new(Column::new(Type::Time)),
            Field::new(Column::new(Type::I64)),
            Field::new(Column::new(Type::U8)),
        ];
        let schema = RowSchema::new(0, &fields).unwrap();
        let text = "é".repeat(150);
        let v = [
            Value::Text(&text),
            Value::Bytes(&[0; 200]),
            Value::Uint(9),
            Value::Blob(&[7; 32]),
            Value::Bytes(&[1; 7]),
            Value::Bool(true),
            Value::Time(-1),
            Value::Int(i64::MIN),
            Value::Uint(255),
        ];
        let mut out = [0u8; ROW_MAX];
        let n = schema.encode(&v, &mut out).unwrap();
        assert_eq!(n, schema.max_len());
        assert_eq!(n, 2 + 2 + 302 + 202 + 2 + 32 + 7 + 1 + 8 + 8 + 1);
        let row = schema.decode(&out[..n]).unwrap();
        assert_eq!((0..9).map(|i| row.get(i).unwrap()).collect::<Vec<_>>(), v);
    }

    #[test]
    fn older_formats_read_defaults() {
        let fields = [
            Field::new(Column::new(Type::U32)),
            Field::new(Column::new(Type::Text(8))),
            Field::added(Column::new(Type::U8), 2, Value::Uint(7)),
            Field::added(Column::new(Type::Text(8)).or_null(), 5, Value::Null),
            Field::added(Column::new(Type::VarBytes(8)), 5, Value::Bytes(b"dflt")),
        ];
        let current = RowSchema::new(6, &fields).unwrap();
        // A format 1 row stores the first two fields only.
        let old = RowSchema::new(1, &fields[..2]).unwrap();
        let bytes = encode(&old, &[Owned::Uint(1), Owned::Text("ab".into())]);
        let row = current.decode(&bytes).unwrap();
        assert_eq!(row.format(), 1);
        assert_eq!(row.stored(), 2);
        assert_eq!(
            read_all(&row),
            [
                Value::Uint(1),
                Value::Text("ab"),
                Value::Uint(7),
                Value::Null,
                Value::Bytes(b"dflt"),
            ]
        );
        // Format 4 stores three.
        let mid = RowSchema::new(4, &fields[..3]).unwrap();
        let bytes = encode(
            &mid,
            &[Owned::Uint(1), Owned::Text("".into()), Owned::Uint(0)],
        );
        let row = current.decode(&bytes).unwrap();
        assert_eq!(row.stored(), 3);
        assert_eq!(row.get(2), Ok(Value::Uint(0)));
        assert_eq!(row.get(4), Ok(Value::Bytes(b"dflt")));
        // A row newer than the schema, or older than a field without a
        // default, is corrupt.
        let early = RowSchema::new(2, &fields[..3]).unwrap();
        assert!(early.decode(&bytes).is_err());
        // A field added later must carry the default older rows read.
        let bare = [
            Field::new(Column::new(Type::U32)),
            Field {
                column: Column::new(Type::U8),
                since: 3,
                default: None,
            },
        ];
        assert_eq!(
            RowSchema::new(3, &bare).err(),
            Some(Error::Invalid("added field without a default"))
        );
    }

    #[test]
    fn schema_refusals() {
        let c = Column::new(Type::U8);
        let too_many = [Field::new(c); TABLE_COLUMNS + 1];
        assert!(RowSchema::new(0, &too_many).is_err());
        assert!(RowSchema::new(0, &too_many[..TABLE_COLUMNS]).is_ok());
        assert!(RowSchema::new(0, &[Field::new(Column::new(Type::Bytes(0)))]).is_err());
        let later = [Field::added(c, 2, Value::Uint(0))];
        assert!(RowSchema::new(1, &later).is_err());
        let order = [
            Field::added(c, 2, Value::Uint(0)),
            Field::added(c, 1, Value::Uint(0)),
        ];
        assert!(RowSchema::new(2, &order).is_err());
        assert!(RowSchema::new(2, &[Field::added(c, 1, Value::Uint(256))]).is_err());
        assert!(RowSchema::new(2, &[Field::added(c, 1, Value::Null)]).is_err());
        assert!(RowSchema::new(2, &[Field::added(c.or_null(), 1, Value::Null)]).is_ok());
    }

    #[test]
    fn encode_refusals() {
        let fields = [
            Field::new(Column::new(Type::Text(u16::MAX))),
            Field::new(Column::new(Type::U16)),
        ];
        let schema = RowSchema::new(0, &fields).unwrap();
        let mut out = vec![0u8; ROW_MAX + 8];
        let big = "a".repeat(65_535);
        assert_eq!(
            schema.encode(&[Value::Text(&big), Value::Uint(1)], &mut out),
            Err(Error::Invalid("row too long"))
        );
        // 2 format + 1 bitmap + 2 fixed + 2 offset.
        let fits = &big[..ROW_MAX - 7];
        assert_eq!(
            schema.encode(&[Value::Text(fits), Value::Uint(1)], &mut out),
            Ok(ROW_MAX)
        );
        assert!(schema.decode(&out[..ROW_MAX]).is_ok());
        assert_eq!(
            schema.encode(
                &[Value::Text(fits), Value::Uint(1)],
                &mut out[..ROW_MAX - 1]
            ),
            Err(Error::Invalid("row buffer too small"))
        );
        let bad: [&[Value<'_>]; 6] = [
            &[Value::Text("a\0"), Value::Uint(1)],
            &[Value::Text("a"), Value::Uint(65_536)],
            &[Value::Text("a"), Value::Int(1)],
            &[Value::Bytes(b"a"), Value::Uint(1)],
            &[Value::Null, Value::Uint(1)],
            &[Value::Text("a")],
        ];
        for values in bad {
            assert!(schema.encode(values, &mut out).is_err(), "{values:?}");
        }
    }

    #[test]
    fn decode_refusals() {
        let fields = [
            Field::new(Column::new(Type::Bool).or_null()),
            Field::new(Column::new(Type::Text(4))),
            Field::new(Column::new(Type::VarBytes(4)).or_null()),
            Field::new(Column::new(Type::U16)),
        ];
        let schema = RowSchema::new(1, &fields).unwrap();
        let good = encode(
            &schema,
            &[
                Owned::Bool(true),
                Owned::Text("ab".into()),
                Owned::Bytes(vec![9]),
                Owned::Uint(0x0102),
            ],
        );
        // format, bitmap, bool, u16, two end offsets, "ab", 09.
        assert_eq!(good, [1, 0, 0, 1, 2, 1, 2, 0, 3, 0, b'a', b'b', 9]);
        assert!(schema.decode(&good).is_ok());
        let bad = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut b = good.clone();
            edit(&mut b);
            schema.decode(&b).err()
        };
        assert!(bad(&|b| b[0] = 2).is_some()); // newer format
        assert!(bad(&|b| b[3] = 2).is_some()); // bool 2
        assert!(bad(&|b| b[2] = 0b10).is_some()); // null bit, not nullable
        assert!(bad(&|b| b[2] = 0b1_0000).is_some()); // bit past the fields
        assert!(bad(&|b| b[2] = 0b1).is_some()); // null with nonzero bytes
        assert!(bad(&|b| b[10] = 0xC3).is_some()); // invalid UTF-8
        assert!(bad(&|b| b[10] = 0).is_some()); // NUL in text
        assert!(bad(&|b| b[6] = 5).is_some()); // end past the bytes
        assert!(bad(&|b| b[8] = 1).is_some()); // offsets decrease
        assert!(bad(&|b| b[8] = 9).is_some()); // offset past the end
        assert!(bad(&|b| b.push(0)).is_some()); // trailing byte
        assert!(bad(&|b| b.truncate(12)).is_some());
        assert!(bad(&|b| b.truncate(1)).is_some());
        assert!(schema.decode(&[0; ROW_MAX + 1]).is_err());
        // A null var field must be empty.
        let mut b = good.clone();
        b[2] = 0b100;
        assert!(schema.decode(&b).is_err());
        b[8] = 2;
        b.pop();
        assert_eq!(schema.decode(&b).unwrap().get(2), Ok(Value::Null));
        // Lengths past a bound.
        let wide = [Field::new(Column::new(Type::Text(8)))];
        let narrow = [Field::new(Column::new(Type::Text(4)))];
        let bytes = encode(
            &RowSchema::new(0, &wide).unwrap(),
            &[Owned::Text("abcde".into())],
        );
        assert!(RowSchema::new(0, &narrow).unwrap().decode(&bytes).is_err());
        let wide = [Field::new(Column::new(Type::VarBytes(8)))];
        let narrow = [Field::new(Column::new(Type::VarBytes(4)))];
        let bytes = encode(
            &RowSchema::new(0, &wide).unwrap(),
            &[Owned::Bytes(vec![0; 5])],
        );
        assert!(RowSchema::new(0, &narrow).unwrap().decode(&bytes).is_err());
    }

    #[test]
    fn mutated_rows_decode_canonically_or_fail() {
        let mut rng = Rng::new(0xB17F);
        for _ in 0..4000 {
            let n = rng.below(12) as usize;
            let mut fields = random_fields(&mut rng, n);
            // Some trailing fields are later additions with defaults.
            let added = rng.below(n as u64 + 1) as usize;
            for (k, f) in fields.iter_mut().skip(n - added).enumerate() {
                f.since = 1 + k as u16;
                f.default = Some(Value::Null);
                f.column.nullable = true;
            }
            let format = added as u16 + 1;
            let schema = RowSchema::new(format, &fields).unwrap();
            let owned: Vec<Owned> = fields
                .iter()
                .map(|f| random_value(&mut rng, f.column))
                .collect();
            let mut bytes = encode(&schema, &owned);
            match rng.below(4) {
                0 => {
                    let i = rng.below(bytes.len() as u64) as usize;
                    bytes[i] ^= 1 << rng.below(8);
                }
                1 => bytes.truncate(rng.below(bytes.len() as u64 + 1) as usize),
                2 => bytes.push(rng.below(256) as u8),
                _ => {
                    let i = rng.below(bytes.len() as u64) as usize;
                    bytes[i] = rng.below(256) as u8;
                }
            }
            let Ok(row) = schema.decode(&bytes) else {
                continue;
            };
            let all = read_all(&row);
            let stored = row.stored();
            let old = RowSchema::new(row.format(), &fields[..stored]).unwrap();
            let mut again = vec![0u8; ROW_MAX];
            let len = old.encode(&all[..stored], &mut again).unwrap();
            assert_eq!(&again[..len], &bytes[..]);
        }
    }
}
