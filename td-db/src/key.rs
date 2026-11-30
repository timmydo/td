//! Memcmp-ordered composite keys (DESIGN.md §9).
//!
//! Each column's encoding is prefix-free, so byte order of two keys over
//! the same columns is [`compare_tuple`](crate::types::compare_tuple)
//! of their values, and every key whose leading columns equal a tuple
//! starts with that tuple's encoding.

use crate::error::Error;
use crate::types::{self, Column, Type, Value, BLOB_ID};

/// The longest encoded key.
pub const KEY_MAX: usize = 1024;
/// Columns in one key: an index's 8 and up to 8 primary key columns.
pub const KEY_COLUMNS: usize = 16;

const SIGN: u64 = 1 << 63;

fn corrupt() -> Error {
    Error::corrupt("key", crate::error::Corrupt::NO_BLOCK)
}

/// A key in a fixed buffer. Equality and order are those of
/// [`KeyBuf::as_bytes`]: bytes past the length are not part of it.
#[derive(Clone, Copy, Debug)]
pub struct KeyBuf {
    bytes: [u8; KEY_MAX],
    len: usize,
}

impl PartialEq for KeyBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for KeyBuf {}

impl PartialOrd for KeyBuf {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyBuf {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl Default for KeyBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyBuf {
    /// The empty key, which sorts before every other.
    pub const fn new() -> Self {
        Self {
            bytes: [0; KEY_MAX],
            len: 0,
        }
    }

    pub fn encode(columns: &[Column], values: &[Value<'_>]) -> Result<Self, Error> {
        let mut key = Self::new();
        key.len = encode(columns, values, &mut key.bytes)?;
        Ok(key)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let mut key = Self::new();
        key.bytes
            .get_mut(..bytes.len())
            .ok_or(Error::Invalid("key too long"))?
            .copy_from_slice(bytes);
        key.len = bytes.len();
        Ok(key)
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Replace the key with [`prefix_end`] of it. False, leaving the key
    /// unchanged, when no key bounds the prefix above.
    pub fn to_prefix_end(&mut self) -> bool {
        match self.bytes.get_mut(..self.len).and_then(prefix_end) {
            Some(len) => {
                self.len = len;
                true
            }
            None => false,
        }
    }
}

struct Writer<'b> {
    out: &'b mut [u8],
    len: usize,
    flip: u8,
}

impl Writer<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self
            .len
            .checked_add(bytes.len())
            .filter(|&end| end <= KEY_MAX)
            .ok_or(Error::Invalid("key too long"))?;
        let dst = self
            .out
            .get_mut(self.len..end)
            .ok_or(Error::Invalid("key buffer too small"))?;
        for (d, s) in dst.iter_mut().zip(bytes) {
            *d = s ^ self.flip;
        }
        self.len = end;
        Ok(())
    }

    fn column(&mut self, column: Column, value: Value<'_>) -> Result<(), Error> {
        value.check(column)?;
        self.flip = if column.descending { 0xFF } else { 0 };
        if column.nullable {
            if value.is_null() {
                return self.bytes(&[0]);
            }
            self.bytes(&[1])?;
        }
        let range = || Error::Invalid("integer out of range");
        match (column.ty, value) {
            (Type::Bool, Value::Bool(b)) => self.bytes(&[u8::from(b)]),
            (Type::U8, Value::Uint(v)) => self.bytes(&[u8::try_from(v).map_err(|_| range())?]),
            (Type::U16, Value::Uint(v)) => {
                self.bytes(&u16::try_from(v).map_err(|_| range())?.to_be_bytes())
            }
            (Type::U32, Value::Uint(v)) => {
                self.bytes(&u32::try_from(v).map_err(|_| range())?.to_be_bytes())
            }
            (Type::U64, Value::Uint(v)) => self.bytes(&v.to_be_bytes()),
            (Type::I64, Value::Int(v)) | (Type::Time, Value::Time(v)) => {
                self.bytes(&((v as u64) ^ SIGN).to_be_bytes())
            }
            (Type::Bytes(_), Value::Bytes(b)) => self.bytes(b),
            (Type::Blob, Value::Blob(b)) => self.bytes(b),
            (Type::Text(_), Value::Text(s)) => {
                self.bytes(s.as_bytes())?;
                self.bytes(&[0])
            }
            (Type::VarBytes(_), Value::Bytes(b)) => {
                for (i, run) in b.split(|&x| x == 0).enumerate() {
                    if i > 0 {
                        self.bytes(&[0, 0xFF])?;
                    }
                    self.bytes(run)?;
                }
                self.bytes(&[0, 0])
            }
            _ => Err(Error::Invalid("value type")),
        }
    }
}

/// Encode `values` over `columns` into `out`, returning its length.
/// Refuses a key over [`KEY_MAX`] bytes, a value its column cannot
/// hold, and a count mismatch. A prefix of an index's columns encodes
/// the prefix every matching key starts with.
pub fn encode(columns: &[Column], values: &[Value<'_>], out: &mut [u8]) -> Result<usize, Error> {
    if columns.len() != values.len() {
        return Err(Error::Invalid("key value count"));
    }
    if columns.len() > KEY_COLUMNS {
        return Err(Error::Invalid("too many key columns"));
    }
    let mut w = Writer {
        out,
        len: 0,
        flip: 0,
    };
    for (column, value) in columns.iter().zip(values) {
        w.column(*column, *value)?;
    }
    Ok(w.len)
}

/// The longest key `columns` can encode to, from their declared bounds.
pub fn max_len(columns: &[Column]) -> usize {
    columns.iter().fold(0usize, |sum, column| {
        let value = match column.ty {
            Type::Text(max) => usize::from(max).saturating_add(1),
            Type::VarBytes(max) => usize::from(max).saturating_mul(2).saturating_add(2),
            ty => ty.fixed_width().unwrap_or(0),
        };
        sum.saturating_add(value)
            .saturating_add(usize::from(column.nullable))
    })
}

/// Where a decoded column's value is.
#[derive(Clone, Copy)]
enum Part {
    Scalar(Value<'static>),
    Key(usize, usize),
    Scratch(usize, usize),
}

struct Scratch<'s> {
    buf: &'s mut [u8],
    len: usize,
}

impl Scratch<'_> {
    fn byte(&mut self, b: u8) -> Result<(), Error> {
        let slot = self
            .buf
            .get_mut(self.len)
            .ok_or(Error::Invalid("key scratch too small"))?;
        *slot = b;
        self.len = self.len.saturating_add(1);
        Ok(())
    }

    fn slice(&self, start: usize) -> &[u8] {
        self.buf.get(start..self.len).unwrap_or_default()
    }
}

struct Reader<'k> {
    key: &'k [u8],
    at: usize,
    flip: u8,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, Error> {
        let b = self.key.get(self.at).ok_or_else(corrupt)?;
        self.at = self.at.saturating_add(1);
        Ok(b ^ self.flip)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let mut out = [0u8; N];
        for b in &mut out {
            *b = self.byte()?;
        }
        Ok(out)
    }

    /// Skip `n` bytes, returning where they start.
    fn take(&mut self, n: usize) -> Result<usize, Error> {
        let start = self.at;
        let end = start.checked_add(n).ok_or_else(corrupt)?;
        if end > self.key.len() {
            return Err(corrupt());
        }
        self.at = end;
        Ok(start)
    }

    /// Copy `n` bytes, uncomplemented, into `scratch`.
    fn copy(&mut self, n: usize, scratch: &mut Scratch<'_>) -> Result<usize, Error> {
        let start = scratch.len;
        for _ in 0..n {
            let b = self.byte()?;
            scratch.byte(b)?;
        }
        Ok(start)
    }

    /// A run of `n` bytes, borrowed when ascending.
    fn run(&mut self, n: usize, scratch: &mut Scratch<'_>) -> Result<Part, Error> {
        if self.flip == 0 {
            Ok(Part::Key(self.take(n)?, n))
        } else {
            Ok(Part::Scratch(self.copy(n, scratch)?, n))
        }
    }

    fn column(&mut self, column: Column, scratch: &mut Scratch<'_>) -> Result<Part, Error> {
        self.flip = if column.descending { 0xFF } else { 0 };
        if column.nullable {
            match self.byte()? {
                0 => return Ok(Part::Scalar(Value::Null)),
                1 => {}
                _ => return Err(corrupt()),
            }
        }
        let scalar = |v| Ok(Part::Scalar(v));
        match column.ty {
            Type::Bool => match self.byte()? {
                0 => scalar(Value::Bool(false)),
                1 => scalar(Value::Bool(true)),
                _ => Err(corrupt()),
            },
            Type::U8 => scalar(Value::Uint(u64::from(self.byte()?))),
            Type::U16 => scalar(Value::Uint(u64::from(u16::from_be_bytes(self.array()?)))),
            Type::U32 => scalar(Value::Uint(u64::from(u32::from_be_bytes(self.array()?)))),
            Type::U64 => scalar(Value::Uint(u64::from_be_bytes(self.array()?))),
            Type::I64 => scalar(Value::Int(self.signed()?)),
            Type::Time => scalar(Value::Time(self.signed()?)),
            Type::Bytes(n) => self.run(usize::from(n), scratch),
            Type::Blob => self.run(BLOB_ID, scratch),
            Type::Text(max) => self.text(max, scratch),
            Type::VarBytes(max) => self.var_bytes(max, scratch),
        }
    }

    fn signed(&mut self) -> Result<i64, Error> {
        Ok((u64::from_be_bytes(self.array()?) ^ SIGN) as i64)
    }

    fn text(&mut self, max: u16, scratch: &mut Scratch<'_>) -> Result<Part, Error> {
        let rest = self.key.get(self.at..).ok_or_else(corrupt)?;
        let n = rest
            .iter()
            .position(|&b| b == self.flip)
            .ok_or_else(corrupt)?;
        let part = self.run(n, scratch)?;
        self.take(1)?;
        let bytes = match part {
            Part::Key(start, _) => self.key.get(start..start.saturating_add(n)),
            Part::Scratch(start, _) => Some(scratch.slice(start)),
            Part::Scalar(_) => None,
        };
        match bytes.and_then(|b| types::text(b, max)) {
            Some(_) => Ok(part),
            None => Err(corrupt()),
        }
    }

    fn var_bytes(&mut self, max: u16, scratch: &mut Scratch<'_>) -> Result<Part, Error> {
        let start = self.at;
        let out = scratch.len;
        let mut n = 0usize;
        let mut escaped = false;
        loop {
            let b = self.byte()?;
            if b == 0 {
                match self.byte()? {
                    0 => break,
                    0xFF => escaped = true,
                    _ => return Err(corrupt()),
                }
            }
            if n >= usize::from(max) {
                return Err(corrupt());
            }
            scratch.byte(b)?;
            n = n.saturating_add(1);
        }
        if self.flip == 0 && !escaped {
            scratch.len = out;
            Ok(Part::Key(start, n))
        } else {
            Ok(Part::Scratch(out, n))
        }
    }
}

fn span(bytes: &[u8], start: usize, n: usize) -> Option<&[u8]> {
    bytes.get(start..start.checked_add(n)?)
}

fn typed(ty: Type, bytes: Option<&[u8]>) -> Result<Value<'_>, Error> {
    let bytes = bytes.ok_or_else(corrupt)?;
    match ty {
        Type::Text(_) => std::str::from_utf8(bytes)
            .map(Value::Text)
            .map_err(|_| corrupt()),
        Type::Blob => <&[u8; BLOB_ID]>::try_from(bytes)
            .map(Value::Blob)
            .map_err(|_| corrupt()),
        _ => Ok(Value::Bytes(bytes)),
    }
}

/// Decode the leading `columns` of `key` into `out`, one value each,
/// returning the bytes they took. Ascending bytes, text and blobs
/// borrow `key`; descending or escaped ones are written to `scratch`.
/// Pass a scratch of at least `key.len()` bytes: variable bytes are
/// staged there while their escapes are checked, even when the value
/// then borrows `key`. Every byte is validated: a key
/// that decodes re-encodes to exactly the bytes taken.
pub fn decode_prefix<'a>(
    columns: &[Column],
    key: &'a [u8],
    scratch: &'a mut [u8],
    out: &mut [Value<'a>],
) -> Result<usize, Error> {
    if columns.len() > KEY_COLUMNS {
        return Err(Error::Invalid("too many key columns"));
    }
    if out.len() != columns.len() {
        return Err(Error::Invalid("key value count"));
    }
    if key.len() > KEY_MAX {
        return Err(corrupt());
    }
    let mut parts = [Part::Scalar(Value::Null); KEY_COLUMNS];
    let mut scratch = Scratch {
        buf: scratch,
        len: 0,
    };
    let mut reader = Reader {
        key,
        at: 0,
        flip: 0,
    };
    for (column, part) in columns.iter().zip(&mut parts) {
        *part = reader.column(*column, &mut scratch)?;
    }
    let Scratch { buf, .. } = scratch;
    let frozen: &'a [u8] = buf;
    for ((column, part), value) in columns.iter().zip(parts).zip(out) {
        *value = match part {
            Part::Scalar(v) => v,
            Part::Key(start, n) => typed(column.ty, span(key, start, n))?,
            Part::Scratch(start, n) => typed(column.ty, span(frozen, start, n))?,
        };
    }
    Ok(reader.at)
}

/// Decode a whole key; bytes past its columns are corruption.
pub fn decode<'a>(
    columns: &[Column],
    key: &'a [u8],
    scratch: &'a mut [u8],
    out: &mut [Value<'a>],
) -> Result<(), Error> {
    if decode_prefix(columns, key, scratch, out)? != key.len() {
        return Err(corrupt());
    }
    Ok(())
}

/// The bytes the leading `columns` take in `key`, validated: where a
/// secondary index key's primary key suffix starts.
pub fn skip(columns: &[Column], key: &[u8]) -> Result<usize, Error> {
    let mut scratch = [0u8; KEY_MAX];
    let mut out = [Value::Null; KEY_COLUMNS];
    let out = out
        .get_mut(..columns.len())
        .ok_or(Error::Invalid("too many key columns"))?;
    decode_prefix(columns, key, &mut scratch, out)
}

/// Rewrite `prefix` in place to the smallest key greater than every key
/// starting with it, returning that key's length: trailing `FF` bytes
/// drop and the last other byte increments. `None` when the prefix is
/// empty or all `FF`, so no key bounds it above.
pub fn prefix_end(prefix: &mut [u8]) -> Option<usize> {
    let last = prefix.iter().rposition(|&b| b != 0xFF)?;
    let b = prefix.get_mut(last)?;
    *b = b.checked_add(1)?;
    last.checked_add(1)
}

/// Write the smallest byte string greater than `key`, `key` then `00`,
/// to `out` and return its length. It may be one byte past
/// [`KEY_MAX`]: it is a bound, not a key.
pub fn successor(key: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    let len = key.len().checked_add(1).ok_or(Error::Invalid("key"))?;
    let dst = out
        .get_mut(..len)
        .ok_or(Error::Invalid("key buffer too small"))?;
    let (head, tail) = dst.split_at_mut(key.len());
    head.copy_from_slice(key);
    tail.fill(0);
    Ok(len)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::sim::Rng;
    use crate::types::compare_tuple;
    use crate::types::gen::{random_column, random_value, values, Owned};
    use std::cmp::Ordering;

    fn enc(columns: &[Column], owned: &[Owned]) -> Vec<u8> {
        let mut out = [0u8; KEY_MAX];
        let n = encode(columns, &values(owned), &mut out).unwrap();
        out[..n].to_vec()
    }

    fn assert_round_trip(columns: &[Column], key: &[u8], expected: &[Value<'_>]) {
        let mut scratch = vec![0u8; key.len()];
        let mut out = vec![Value::Null; columns.len()];
        decode(columns, key, &mut scratch, &mut out).unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn codec_corruption_names_no_block() {
        let cols = [Column::new(Type::Bool)];
        let mut scratch = [0u8; 4];
        let mut out = [Value::Null];
        let e = decode(&cols, &[2], &mut scratch, &mut out).unwrap_err();
        assert_eq!(e, Error::corrupt("key", crate::error::Corrupt::NO_BLOCK));
        assert_eq!(e.to_string(), "corrupt key");
    }

    #[test]
    fn keybuf_compares_only_its_bytes() {
        let mut a = KeyBuf::from_bytes(&[1, 0xFF]).unwrap();
        assert!(a.to_prefix_end());
        assert_eq!(a.as_bytes(), &[2]);
        assert_eq!(a, KeyBuf::from_bytes(&[2]).unwrap());
        assert!(a < KeyBuf::from_bytes(&[2, 0]).unwrap());
        assert!(a > KeyBuf::from_bytes(&[1, 0xFF, 0xFF]).unwrap());
    }

    #[test]
    fn byte_order_is_tuple_order() {
        let mut rng = Rng::new(0x006b_6579);
        for _ in 0..4000 {
            let n = 1 + rng.below(5) as usize;
            let columns: Vec<Column> = (0..n).map(|_| random_column(&mut rng)).collect();
            let a: Vec<Owned> = columns.iter().map(|c| random_value(&mut rng, *c)).collect();
            let mut b: Vec<Owned> = columns.iter().map(|c| random_value(&mut rng, *c)).collect();
            // Share a prefix often, so later columns decide.
            let shared = rng.below(n as u64 + 1) as usize;
            b[..shared].clone_from_slice(&a[..shared]);
            let (ka, kb) = (enc(&columns, &a), enc(&columns, &b));
            let typed = compare_tuple(&columns, &values(&a), &values(&b));
            assert_eq!(ka.cmp(&kb), typed, "{columns:?} {a:?} {b:?}");
            assert_eq!(ka == kb, typed == Ordering::Equal);
            // A prefix tuple's encoding is a prefix of the key.
            let k = rng.below(n as u64 + 1) as usize;
            assert!(ka.starts_with(&enc(&columns[..k], &a[..k])));
        }
    }

    #[test]
    fn round_trip_and_skip() {
        let mut rng = Rng::new(7);
        for _ in 0..3000 {
            let n = 1 + rng.below(KEY_COLUMNS as u64) as usize;
            let columns: Vec<Column> = (0..n).map(|_| random_column(&mut rng)).collect();
            let owned: Vec<Owned> = columns.iter().map(|c| random_value(&mut rng, *c)).collect();
            let key = enc(&columns, &owned);
            assert!(key.len() <= max_len(&columns));
            assert_round_trip(&columns, &key, &values(&owned));
            let k = rng.below(n as u64 + 1) as usize;
            let head = enc(&columns[..k], &owned[..k]);
            assert_eq!(skip(&columns[..k], &key).unwrap(), head.len());
            // Trailing bytes are refused by `decode`, not by the prefix form.
            let mut longer = key.clone();
            longer.push(0);
            let mut scratch = [0u8; KEY_MAX + 1];
            let mut out = vec![Value::Null; n];
            assert!(decode(&columns, &longer, &mut scratch, &mut out).is_err());
            let mut scratch = [0u8; KEY_MAX + 1];
            assert_eq!(
                decode_prefix(&columns, &longer, &mut scratch, &mut out).unwrap(),
                key.len()
            );
        }
    }

    #[test]
    fn ascending_values_borrow_the_key() {
        let columns = [
            Column::new(Type::Bytes(2)),
            Column::new(Type::Text(4)),
            Column::new(Type::VarBytes(4)),
            Column::new(Type::VarBytes(4)),
            Column::new(Type::Text(4)).desc(),
        ];
        let v = [
            Value::Bytes(b"ab"),
            Value::Text("cd"),
            Value::Bytes(b"ef"),
            Value::Bytes(b"g\0"),
            Value::Text("hi"),
        ];
        let key = KeyBuf::encode(&columns, &v).unwrap();
        let bytes = key.as_bytes();
        let mut scratch = [0u8; 16];
        let mut out = [Value::Null; 5];
        decode(&columns, bytes, &mut scratch, &mut out).unwrap();
        assert_eq!(out, v);
        let inside = |v: Value<'_>| {
            let x = match v {
                Value::Bytes(b) => b,
                Value::Text(t) => t.as_bytes(),
                _ => &[],
            };
            !x.is_empty() && bytes.as_ptr_range().contains(&x.as_ptr())
        };
        assert!(inside(out[0]));
        assert!(inside(out[1]));
        assert!(inside(out[2]));
        // Escaped and descending values come from the scratch.
        assert!(!inside(out[3]));
        assert!(!inside(out[4]));
        // The scratch need not exceed the key.
        let mut small = [0u8; 2];
        let mut out = [Value::Null; 5];
        assert_eq!(
            decode(&columns, bytes, &mut small, &mut out),
            Err(Error::Invalid("key scratch too small"))
        );
    }

    #[test]
    fn spec_bytes() {
        let k = |c: Column, v: Value<'_>| enc_one(c, v);
        let c = Column::new;
        assert_eq!(k(c(Type::Bool), Value::Bool(true)), [1]);
        assert_eq!(k(c(Type::U16), Value::Uint(0x0102)), [1, 2]);
        assert_eq!(
            k(c(Type::I64), Value::Int(-1)),
            [0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        assert_eq!(
            k(c(Type::Time), Value::Time(0)),
            [0x80, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(k(c(Type::Text(4)), Value::Text("ab")), b"ab\0");
        assert_eq!(
            k(c(Type::VarBytes(4)), Value::Bytes(&[1, 0, 2])),
            [1, 0, 0xFF, 2, 0, 0]
        );
        assert_eq!(k(c(Type::U8).or_null(), Value::Null), [0]);
        assert_eq!(k(c(Type::U8).or_null(), Value::Uint(5)), [1, 5]);
        assert_eq!(k(c(Type::U8).or_null().desc(), Value::Null), [0xFF]);
        assert_eq!(
            k(c(Type::U8).or_null().desc(), Value::Uint(5)),
            [0xFE, 0xFA]
        );
        assert_eq!(k(c(Type::Text(4)).desc(), Value::Text("")), [0xFF]);
    }

    fn enc_one(column: Column, value: Value<'_>) -> Vec<u8> {
        let mut out = [0u8; KEY_MAX];
        let n = encode(&[column], &[value], &mut out).unwrap();
        out[..n].to_vec()
    }

    #[test]
    fn worst_case_is_a_tight_bound() {
        let columns = [
            Column::new(Type::VarBytes(300)).or_null(),
            Column::new(Type::Text(200)).desc(),
            Column::new(Type::Bytes(10)).or_null(),
            Column::new(Type::U32),
            Column::new(Type::Time).or_null().desc(),
            Column::new(Type::Bool),
            Column::new(Type::Blob),
        ];
        let zeros = [0u8; 300];
        let text = "x".repeat(200);
        let v = [
            Value::Bytes(&zeros),
            Value::Text(&text),
            Value::Bytes(&zeros[..10]),
            Value::Uint(1),
            Value::Time(-5),
            Value::Bool(false),
            Value::Blob(&[0; 32]),
        ];
        let mut out = [0u8; KEY_MAX];
        let n = encode(&columns, &v, &mut out).unwrap();
        assert_eq!(n, max_len(&columns));
        assert_eq!(n, 603 + 201 + 11 + 4 + 9 + 1 + 32);
        // One more escaped byte would not fit.
        let big = [Column::new(Type::VarBytes(600))];
        assert_eq!(max_len(&big), 1202);
        let zeros = [0u8; 600];
        assert_eq!(
            encode(&big, &[Value::Bytes(&zeros[..511])], &mut out),
            Ok(1024)
        );
        assert_eq!(
            encode(&big, &[Value::Bytes(&zeros[..512])], &mut out),
            Err(Error::Invalid("key too long"))
        );
        assert_eq!(
            encode(&big, &[Value::Bytes(&zeros[..511])], &mut out[..1023]),
            Err(Error::Invalid("key buffer too small"))
        );
    }

    #[test]
    fn refusals() {
        let mut out = [0u8; KEY_MAX];
        let c = Column::new;
        let one = |col, v| encode(&[col], &[v], &mut [0u8; KEY_MAX]);
        assert!(one(c(Type::Text(8)), Value::Text("a\0b")).is_err());
        assert!(one(c(Type::Text(1)), Value::Text("ab")).is_err());
        assert!(one(c(Type::U8), Value::Uint(256)).is_err());
        assert!(one(c(Type::U8), Value::Int(1)).is_err());
        assert!(one(c(Type::U8), Value::Null).is_err());
        assert!(one(c(Type::Bytes(2)), Value::Bytes(b"abc")).is_err());
        assert!(encode(&[c(Type::U8)], &[], &mut out).is_err());
        let many = [c(Type::U8); KEY_COLUMNS + 1];
        let vals = [Value::Uint(0); KEY_COLUMNS + 1];
        assert!(encode(&many, &vals, &mut out).is_err());
        assert!(skip(&many, &[0; KEY_COLUMNS + 1]).is_err());

        // Invalid UTF-8, NUL-free but bad, and lengths past the bound.
        let dec = |col: Column, key: &[u8]| {
            let mut s = [0u8; KEY_MAX];
            let mut o = [Value::Null];
            decode(&[col], key, &mut s, &mut o).map(|_| ())
        };
        assert!(dec(c(Type::Text(4)), &[0xC3, 0x28, 0]).is_err());
        assert!(dec(c(Type::Text(4)).desc(), &[!0xC3, !0x28, 0xFF]).is_err());
        assert!(dec(c(Type::Text(2)), b"abc\0").is_err());
        assert!(dec(c(Type::Text(3)), b"abc\0").is_ok());
        assert!(dec(c(Type::Text(3)), b"abc").is_err());
        assert!(dec(c(Type::VarBytes(2)), &[1, 2, 3, 0, 0]).is_err());
        assert!(dec(c(Type::VarBytes(2)), &[1, 0, 1, 0, 0]).is_err());
        assert!(dec(c(Type::VarBytes(2)), &[1, 0]).is_err());
        assert!(dec(c(Type::Bool), &[2]).is_err());
        assert!(dec(c(Type::U8).or_null(), &[2, 0]).is_err());
        assert!(dec(c(Type::U16), &[1]).is_err());
        assert!(dec(c(Type::Blob), &[0; 31]).is_err());
        assert!(dec(c(Type::U8), &[0; KEY_MAX + 1]).is_err());
    }

    #[test]
    fn mutated_keys_decode_canonically_or_fail() {
        let mut rng = Rng::new(0xF1F1);
        for _ in 0..3000 {
            let n = 1 + rng.below(6) as usize;
            let columns: Vec<Column> = (0..n).map(|_| random_column(&mut rng)).collect();
            let owned: Vec<Owned> = columns.iter().map(|c| random_value(&mut rng, *c)).collect();
            let mut key = enc(&columns, &owned);
            match rng.below(3) {
                0 if !key.is_empty() => {
                    let i = rng.below(key.len() as u64) as usize;
                    key[i] ^= 1 << rng.below(8);
                }
                1 => key.truncate(rng.below(key.len() as u64 + 1) as usize),
                _ if !key.is_empty() => {
                    let i = rng.below(key.len() as u64) as usize;
                    key[i] = rng.below(256) as u8;
                }
                _ => {}
            }
            let mut scratch = vec![0u8; key.len()];
            let mut out = vec![Value::Null; n];
            if decode(&columns, &key, &mut scratch, &mut out).is_ok() {
                let mut again = [0u8; KEY_MAX];
                let len = encode(&columns, &out, &mut again).unwrap();
                assert_eq!(&again[..len], &key[..]);
            }
        }
    }

    #[test]
    fn prefix_end_bounds_every_extension() {
        let mut p = [1, 0xFF, 0xFF];
        assert_eq!(prefix_end(&mut p), Some(1));
        assert_eq!(p[0], 2);
        assert_eq!(prefix_end(&mut [0xFF, 0xFF]), None);
        assert_eq!(prefix_end(&mut []), None);

        let mut rng = Rng::new(99);
        for _ in 0..2000 {
            let n = 2 + rng.below(4) as usize;
            let columns: Vec<Column> = (0..n).map(|_| random_column(&mut rng)).collect();
            let a: Vec<Owned> = columns.iter().map(|c| random_value(&mut rng, *c)).collect();
            let b: Vec<Owned> = columns.iter().map(|c| random_value(&mut rng, *c)).collect();
            let k = 1 + rng.below(n as u64 - 1) as usize;
            let mut bound = KeyBuf::encode(&columns[..k], &values(&a[..k])).unwrap();
            let prefix = bound;
            let ka = enc(&columns, &a);
            let kb = enc(&columns, &b);
            if !bound.to_prefix_end() {
                assert!(prefix.as_bytes().iter().all(|&x| x == 0xFF));
                continue;
            }
            let end = bound.as_bytes();
            assert!(ka.as_slice() < end);
            assert!(prefix.as_bytes() < end);
            // Every key is below the end exactly when it has the prefix
            // or sorts before it.
            let below = kb.as_slice() < end;
            let has = kb.starts_with(prefix.as_bytes());
            assert_eq!(below, has || kb.as_slice() < prefix.as_bytes());
        }
    }

    #[test]
    fn successor_is_the_next_byte_string() {
        let mut out = [9u8; KEY_MAX + 1];
        assert_eq!(successor(b"ab", &mut out), Ok(3));
        assert_eq!(&out[..3], b"ab\0");
        let full = [0xFF; KEY_MAX];
        assert_eq!(successor(&full, &mut out), Ok(KEY_MAX + 1));
        assert!(successor(&full, &mut [0u8; KEY_MAX]).is_err());
        let a = b"ab".as_slice();
        let mut o = [0u8; 4];
        let n = successor(a, &mut o).unwrap();
        assert!(a < &o[..n]);
        assert!(&o[..n] < b"ab\x00\x00".as_slice());
        assert!(&o[..n] < b"ab\x01".as_slice());
    }

    #[test]
    fn keybuf() {
        let k = KeyBuf::from_bytes(b"abc").unwrap();
        assert_eq!(k.as_bytes(), b"abc");
        assert_eq!(k.len(), 3);
        assert!(!k.is_empty());
        assert!(KeyBuf::default().is_empty());
        assert!(KeyBuf::from_bytes(&[0; KEY_MAX + 1]).is_err());
        let mut all = KeyBuf::from_bytes(&[0xFF; 3]).unwrap();
        assert!(!all.to_prefix_end());
        assert_eq!(all.len(), 3);
    }
}
