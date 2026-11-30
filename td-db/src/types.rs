//! Column types, borrowed values and their order (DESIGN.md §9, §13).

use crate::error::Error;
use std::cmp::Ordering;

/// The largest `bytes(N)`.
pub const BYTES_MAX: u16 = 1024;
/// Columns per table, key columns included (DESIGN.md §18). A row
/// schema holds only the non-key ones and is held to this alone; the
/// schema compiler enforces the sum.
pub const TABLE_COLUMNS: usize = 64;
/// A blob column holds the blob's 32-byte id.
pub const BLOB_ID: usize = 32;

/// A column type. Bounds are in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    Bool,
    U8,
    U16,
    U32,
    U64,
    I64,
    /// Milliseconds since the Unix epoch.
    Time,
    /// `bytes(N)`: exactly N bytes, 1 ≤ N ≤ 1,024.
    Bytes(u16),
    /// `bytes(..N)`: at most N bytes, N ≥ 1.
    VarBytes(u16),
    /// `text(N)`: at most N bytes of UTF-8 without NUL, N ≥ 1.
    Text(u16),
    /// A blob id.
    Blob,
}

impl Type {
    /// Refuse a bound outside the limits.
    pub fn validate(self) -> Result<(), Error> {
        match self {
            Type::Bytes(n) if n == 0 || n > BYTES_MAX => Err(Error::Invalid("bytes(N) bound")),
            Type::VarBytes(0) | Type::Text(0) => Err(Error::Invalid("zero length bound")),
            _ => Ok(()),
        }
    }

    /// The width of a fixed-width type; `None` for a variable one.
    pub fn fixed_width(self) -> Option<usize> {
        match self {
            Type::Bool | Type::U8 => Some(1),
            Type::U16 => Some(2),
            Type::U32 => Some(4),
            Type::U64 | Type::I64 | Type::Time => Some(8),
            Type::Bytes(n) => Some(usize::from(n)),
            Type::Blob => Some(BLOB_ID),
            Type::VarBytes(_) | Type::Text(_) => None,
        }
    }
}

/// A column: its type, whether it admits null, and, in a key, whether
/// it sorts descending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Column {
    pub ty: Type,
    pub nullable: bool,
    pub descending: bool,
}

impl Column {
    pub const fn new(ty: Type) -> Self {
        Self {
            ty,
            nullable: false,
            descending: false,
        }
    }

    /// The same column admitting null.
    pub const fn or_null(self) -> Self {
        Self {
            nullable: true,
            ..self
        }
    }

    /// The same column sorting descending in a key.
    pub const fn desc(self) -> Self {
        Self {
            descending: true,
            ..self
        }
    }
}

/// A value borrowed from a parameter, a key or a row. `Uint` carries
/// every unsigned type and `Bytes` both `bytes(N)` and `bytes(..N)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Uint(u64),
    Int(i64),
    Time(i64),
    Bytes(&'a [u8]),
    Text(&'a str),
    Blob(&'a [u8; BLOB_ID]),
}

impl Value<'_> {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Refuse a value the column cannot hold. There is no conversion.
    pub fn check(&self, column: Column) -> Result<(), Error> {
        let fits = |v: u64, max: u64| {
            if v <= max {
                Ok(())
            } else {
                Err(Error::Invalid("integer out of range"))
            }
        };
        match (column.ty, *self) {
            (_, Value::Null) if column.nullable => Ok(()),
            (_, Value::Null) => Err(Error::Invalid("null in a non-nullable column")),
            (Type::Bool, Value::Bool(_))
            | (Type::U64, Value::Uint(_))
            | (Type::I64, Value::Int(_))
            | (Type::Time, Value::Time(_))
            | (Type::Blob, Value::Blob(_)) => Ok(()),
            (Type::U8, Value::Uint(v)) => fits(v, u64::from(u8::MAX)),
            (Type::U16, Value::Uint(v)) => fits(v, u64::from(u16::MAX)),
            (Type::U32, Value::Uint(v)) => fits(v, u64::from(u32::MAX)),
            (Type::Bytes(n), Value::Bytes(b)) if b.len() == usize::from(n) => Ok(()),
            (Type::VarBytes(max), Value::Bytes(b)) if b.len() <= usize::from(max) => Ok(()),
            (Type::Bytes(_) | Type::VarBytes(_), Value::Bytes(_)) => {
                Err(Error::Invalid("bytes length"))
            }
            (Type::Text(max), Value::Text(s)) => {
                if s.len() > usize::from(max) {
                    Err(Error::Invalid("text length"))
                } else if s.as_bytes().contains(&0) {
                    Err(Error::Invalid("NUL in text"))
                } else {
                    Ok(())
                }
            }
            _ => Err(Error::Invalid("value type")),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Uint(_) => 2,
            Value::Int(_) => 3,
            Value::Time(_) => 4,
            Value::Bytes(_) => 5,
            Value::Text(_) => 6,
            Value::Blob(_) => 7,
        }
    }
}

/// The order keys encode: null first, then the type's natural order;
/// bytes and text compare bytewise, a prefix first. Values of different
/// types, which no column holds together, order by type.
pub fn compare(a: &Value<'_>, b: &Value<'_>) -> Ordering {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Uint(x), Value::Uint(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) | (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Blob(x), Value::Blob(y)) => x.cmp(y),
        _ => a.rank().cmp(&b.rank()),
    }
}

/// Lexicographic order of two tuples over `columns`, each descending
/// column reversed; a tuple that is a prefix of the other sorts first.
/// This is the order of their encoded keys.
pub fn compare_tuple(columns: &[Column], a: &[Value<'_>], b: &[Value<'_>]) -> Ordering {
    for (column, (x, y)) in columns.iter().zip(a.iter().zip(b)) {
        let order = compare(x, y);
        let order = if column.descending {
            order.reverse()
        } else {
            order
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

/// Bytes as the text of a `text(max)` column, or `None`.
pub(crate) fn text(bytes: &[u8], max: u16) -> Option<&str> {
    if bytes.len() > usize::from(max) || bytes.contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Seeded generators the encoding tests share.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod gen {
    use super::*;
    use crate::sim::Rng;

    /// An owned value the tests can borrow from.
    #[derive(Clone, Debug)]
    pub(crate) enum Owned {
        Null,
        Bool(bool),
        Uint(u64),
        Int(i64),
        Time(i64),
        Bytes(Vec<u8>),
        Text(String),
        Blob([u8; 32]),
    }

    impl Owned {
        pub(crate) fn value(&self) -> Value<'_> {
            match self {
                Owned::Null => Value::Null,
                Owned::Bool(b) => Value::Bool(*b),
                Owned::Uint(v) => Value::Uint(*v),
                Owned::Int(v) => Value::Int(*v),
                Owned::Time(v) => Value::Time(*v),
                Owned::Bytes(b) => Value::Bytes(b),
                Owned::Text(s) => Value::Text(s),
                Owned::Blob(b) => Value::Blob(b),
            }
        }
    }

    pub(crate) fn random_type(rng: &mut Rng) -> Type {
        let small = |rng: &mut Rng| 1 + rng.below(6) as u16;
        match rng.below(11) {
            0 => Type::Bool,
            1 => Type::U8,
            2 => Type::U16,
            3 => Type::U32,
            4 => Type::U64,
            5 => Type::I64,
            6 => Type::Time,
            7 => Type::Bytes(small(rng)),
            8 => Type::VarBytes(small(rng)),
            9 => Type::Text(small(rng) * 3),
            _ => Type::Blob,
        }
    }

    pub(crate) fn random_column(rng: &mut Rng) -> Column {
        Column {
            ty: random_type(rng),
            nullable: rng.below(3) == 0,
            descending: rng.below(2) == 0,
        }
    }

    fn uint(rng: &mut Rng, max: u64) -> u64 {
        match rng.below(5) {
            0 => 0,
            1 => max,
            2 => rng.below(3),
            3 => max - rng.below(3),
            _ => rng.next_u64() % max.saturating_add(1).max(1),
        }
        .min(max)
    }

    fn int(rng: &mut Rng) -> i64 {
        match rng.below(6) {
            0 => 0,
            1 => i64::MIN,
            2 => i64::MAX,
            3 => rng.below(5) as i64 - 2,
            4 => i64::MIN + rng.below(2) as i64,
            _ => rng.next_u64() as i64,
        }
    }

    /// Bytes from a small alphabet, so ties and escapes are common.
    fn bytes(rng: &mut Rng, len: usize) -> Vec<u8> {
        const ALPHABET: &[u8] = &[0, 0, 1, 0x7F, 0xFE, 0xFF];
        (0..len)
            .map(|_| ALPHABET[rng.below(ALPHABET.len() as u64) as usize])
            .collect()
    }

    fn text(rng: &mut Rng, max: usize) -> String {
        const ALPHABET: &[&str] = &["a", "b", "\u{1}", "\u{7F}", "é", "\u{FFFF}", "\u{10FFFF}"];
        let mut s = String::new();
        loop {
            let c = ALPHABET[rng.below(ALPHABET.len() as u64) as usize];
            if s.len() + c.len() > max || rng.below(4) == 0 {
                return s;
            }
            s.push_str(c);
        }
    }

    pub(crate) fn random_value(rng: &mut Rng, column: Column) -> Owned {
        if column.nullable && rng.below(4) == 0 {
            return Owned::Null;
        }
        match column.ty {
            Type::Bool => Owned::Bool(rng.below(2) == 1),
            Type::U8 => Owned::Uint(uint(rng, u8::MAX.into())),
            Type::U16 => Owned::Uint(uint(rng, u16::MAX.into())),
            Type::U32 => Owned::Uint(uint(rng, u32::MAX.into())),
            Type::U64 => Owned::Uint(uint(rng, u64::MAX)),
            Type::I64 => Owned::Int(int(rng)),
            Type::Time => Owned::Time(int(rng)),
            Type::Bytes(n) => Owned::Bytes(bytes(rng, n.into())),
            Type::VarBytes(max) => {
                let len = rng.below(u64::from(max) + 1) as usize;
                Owned::Bytes(bytes(rng, len))
            }
            Type::Text(max) => Owned::Text(text(rng, max.into())),
            Type::Blob => {
                let mut b = [0u8; 32];
                b[31] = rng.below(3) as u8;
                if rng.below(2) == 0 {
                    rng.fill(&mut b);
                }
                Owned::Blob(b)
            }
        }
    }

    pub(crate) fn values(owned: &[Owned]) -> Vec<Value<'_>> {
        owned.iter().map(Owned::value).collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn check_refuses_what_a_column_cannot_hold() {
        let c = Column::new;
        assert!(Value::Uint(255).check(c(Type::U8)).is_ok());
        assert!(Value::Uint(256).check(c(Type::U8)).is_err());
        assert!(Value::Uint(65_535).check(c(Type::U16)).is_ok());
        assert!(Value::Uint(65_536).check(c(Type::U16)).is_err());
        assert!(Value::Uint(u64::from(u32::MAX)).check(c(Type::U32)).is_ok());
        assert!(Value::Uint(u64::from(u32::MAX) + 1)
            .check(c(Type::U32))
            .is_err());
        assert!(Value::Uint(u64::MAX).check(c(Type::U64)).is_ok());
        assert!(Value::Int(-1).check(c(Type::U64)).is_err());
        assert!(Value::Int(-1).check(c(Type::Time)).is_err());
        assert!(Value::Time(-1).check(c(Type::Time)).is_ok());
        assert!(Value::Null.check(c(Type::Bool)).is_err());
        assert!(Value::Null.check(c(Type::Bool).or_null()).is_ok());
        assert!(Value::Bytes(&[1, 2]).check(c(Type::Bytes(2))).is_ok());
        assert!(Value::Bytes(&[1]).check(c(Type::Bytes(2))).is_err());
        assert!(Value::Bytes(&[1, 2]).check(c(Type::VarBytes(2))).is_ok());
        assert!(Value::Bytes(&[1, 2, 3])
            .check(c(Type::VarBytes(2)))
            .is_err());
        assert!(Value::Text("ab").check(c(Type::Text(2))).is_ok());
        assert!(Value::Text("é").check(c(Type::Text(1))).is_err());
        assert!(Value::Text("a\0").check(c(Type::Text(8))).is_err());
        assert!(Value::Text("a").check(c(Type::VarBytes(8))).is_err());
        assert!(Value::Blob(&[0; 32]).check(c(Type::Blob)).is_ok());
        assert!(Value::Bytes(&[0; 32]).check(c(Type::Blob)).is_err());
    }

    #[test]
    fn type_bounds() {
        assert!(Type::Bytes(1).validate().is_ok());
        assert!(Type::Bytes(1024).validate().is_ok());
        assert!(Type::Bytes(0).validate().is_err());
        assert!(Type::Bytes(1025).validate().is_err());
        assert!(Type::Text(0).validate().is_err());
        assert!(Type::VarBytes(0).validate().is_err());
        assert!(Type::Text(u16::MAX).validate().is_ok());
    }

    #[test]
    fn compare_orders_null_first_and_prefixes_first() {
        assert_eq!(compare(&Value::Null, &Value::Int(i64::MIN)), Ordering::Less);
        assert_eq!(compare(&Value::Int(-1), &Value::Int(0)), Ordering::Less);
        assert_eq!(
            compare(&Value::Bytes(b"ab"), &Value::Bytes(b"ab\0")),
            Ordering::Less
        );
        assert_eq!(
            compare(&Value::Text("é"), &Value::Text("z")),
            Ordering::Greater
        );
        let cols = [Column::new(Type::U8), Column::new(Type::U8).desc()];
        let t = |a, b| [Value::Uint(a), Value::Uint(b)];
        assert_eq!(compare_tuple(&cols, &t(1, 2), &t(1, 3)), Ordering::Greater);
        assert_eq!(compare_tuple(&cols, &t(0, 2), &t(1, 3)), Ordering::Less);
        assert_eq!(
            compare_tuple(&cols, &t(1, 2)[..1], &t(1, 3)),
            Ordering::Less
        );
    }

    #[test]
    fn text_from_bytes() {
        assert_eq!(text(b"abc", 3), Some("abc"));
        assert_eq!(text(b"abc", 2), None);
        assert_eq!(text(b"a\0c", 3), None);
        assert_eq!(text(&[0xC3], 3), None);
    }
}
