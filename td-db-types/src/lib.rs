#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-db's column types and the worst-case widths their encodings take
//! (`td-db/DESIGN.md` §9, §13), the tallest tree and the overflow
//! pages a long value takes (§8), and the borrowed
//! [`Value`] of a column, a parameter or a result item: the one
//! definition the engine's codec and B+tree, td-db-client's schema
//! compiler and wire codec, td-db-plan's bounds and td-db-server's
//! executor all use. The key and row codecs, which write and read
//! those bytes in a store, stay in td-db.

/// The largest `bytes(N)`.
pub const BYTES_MAX: u16 = 1024;
/// The longest encoded key.
pub const KEY_MAX: usize = 1120;
/// Columns in one encoded key: an index's 8 and its primary key suffix.
pub const KEY_COLUMNS: usize = 16;
/// The longest row value.
pub const ROW_MAX: usize = 65_536;
/// A blob column holds the blob's 32-byte id.
pub const BLOB_ID: usize = 32;
/// Columns per table, key columns included (DESIGN.md §18). The engine's
/// row schema holds only the non-key ones and is held to this alone;
/// the schema compiler enforces the sum.
pub const TABLE_COLUMNS: usize = 64;
/// The tallest tree: a get reads at most this many pages, and the
/// value's overflow pages ([`overflow_pages`]).
pub const MAX_HEIGHT: usize = 8;
/// A leaf key plus its inline value at most (DESIGN.md §8). A longer
/// value keeps a head inline and the rest in overflow pages.
pub const INLINE_MAX: usize = 4000;
/// The value bytes one overflow page holds: a block less its header.
pub const OVERFLOW_PAGE: usize = 8192 - 48;
/// The most overflow pages one value takes: a [`ROW_MAX`] value under
/// a [`KEY_MAX`] key.
pub const OVERFLOW_PAGES: usize = 8;
/// An overflow cell's value bytes besides its head: `total:u32` and
/// room for [`OVERFLOW_PAGES`] pointers of 24 bytes.
const OVERFLOW_FIXED: usize = 4 + 24 * OVERFLOW_PAGES;

/// The head an overflow value under a key of `klen` bytes keeps inline:
/// what the inline limit leaves beside the key and the cell's fixed
/// part.
pub const fn overflow_head(klen: usize) -> usize {
    INLINE_MAX.saturating_sub(klen.saturating_add(OVERFLOW_FIXED))
}

/// The overflow pages a value of `vlen` bytes under a key of `klen`
/// takes: none when the two fit [`INLINE_MAX`], else the bytes past
/// its head in whole pages, the last one partial.
pub const fn overflow_pages(klen: usize, vlen: usize) -> usize {
    if klen.saturating_add(vlen) <= INLINE_MAX {
        0
    } else {
        vlen.saturating_sub(overflow_head(klen))
            .div_ceil(OVERFLOW_PAGE)
    }
}

const _: () = assert!(overflow_pages(KEY_MAX, ROW_MAX) == OVERFLOW_PAGES);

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
    pub fn validate(self) -> Result<(), &'static str> {
        match self {
            Type::Bytes(n) if n == 0 || n > BYTES_MAX => Err("bytes(N) is 1 to 1,024"),
            Type::VarBytes(0) | Type::Text(0) => Err("a bound is 1 to 65,535"),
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

    /// The most bytes a value takes in a key (DESIGN.md §9): text ends
    /// in `00`, variable bytes escape each `00` as two bytes and end in
    /// two, a nullable column adds its marker, and a descending column
    /// is the same length complemented.
    pub fn key_width(self, nullable: bool) -> usize {
        let value = match self {
            Type::Text(max) => usize::from(max) + 1,
            Type::VarBytes(max) => usize::from(max) * 2 + 2,
            ty => ty.fixed_width().unwrap_or(0),
        };
        value + usize::from(nullable)
    }

    /// The most bytes a value takes in a row value: its width, or its
    /// bound and a `u16` end offset (DESIGN.md §9).
    pub fn row_width(self) -> usize {
        match self {
            Type::Text(max) | Type::VarBytes(max) => usize::from(max) + 2,
            ty => ty.fixed_width().unwrap_or(0),
        }
    }
}

/// A value borrowed from a parameter, a key, a row or a frame. `Uint`
/// carries every unsigned type and `Bytes` both `bytes(N)` and
/// `bytes(..N)`.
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

    /// Refuse a value a column of `ty` cannot hold, and null unless
    /// `nullable`. There is no conversion.
    pub fn fits(&self, ty: Type, nullable: bool) -> Result<(), &'static str> {
        let fits = |v: u64, max: u64| {
            if v <= max {
                Ok(())
            } else {
                Err("integer out of range")
            }
        };
        match (ty, *self) {
            (_, Value::Null) if nullable => Ok(()),
            (_, Value::Null) => Err("null in a non-nullable column"),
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
            (Type::Bytes(_) | Type::VarBytes(_), Value::Bytes(_)) => Err("bytes length"),
            (Type::Text(max), Value::Text(s)) => {
                if s.len() > usize::from(max) {
                    Err("text length")
                } else if s.as_bytes().contains(&0) {
                    Err("NUL in text")
                } else {
                    Ok(())
                }
            }
            _ => Err("value type"),
        }
    }
}

/// The longest key over columns of these types and nullability.
pub fn key_max_len(columns: impl IntoIterator<Item = (Type, bool)>) -> usize {
    columns.into_iter().fold(0usize, |sum, (ty, nullable)| {
        sum.saturating_add(ty.key_width(nullable))
    })
}

/// The longest row value holding fields of these types: `format:u16`, a
/// null bitmap of a bit per field, then each field's width.
pub fn row_max_len(fields: impl IntoIterator<Item = Type>) -> usize {
    let mut count = 0usize;
    let mut sum = 2usize;
    for ty in fields {
        count = count.saturating_add(1);
        sum = sum.saturating_add(ty.row_width());
    }
    sum.saturating_add(count.div_ceil(8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_pages_hold_a_value_past_its_head() {
        assert_eq!(overflow_pages(3, INLINE_MAX - 3), 0);
        assert_eq!(overflow_pages(3, INLINE_MAX - 2), 1);
        assert_eq!(overflow_head(3), INLINE_MAX - 3 - 196);
        let head = overflow_head(10);
        assert_eq!(overflow_pages(10, head + OVERFLOW_PAGE), 1);
        assert_eq!(overflow_pages(10, head + OVERFLOW_PAGE + 1), 2);
        assert_eq!(overflow_pages(10, ROW_MAX), 8);
        assert_eq!(overflow_pages(KEY_MAX, ROW_MAX), OVERFLOW_PAGES);
        // The cell keeps its key, head and pointers within the limit.
        for klen in [0, 1, 500, KEY_MAX] {
            for vlen in [INLINE_MAX - klen + 1, 16_384, ROW_MAX] {
                let n = overflow_pages(klen, vlen);
                assert!(klen + 4 + 24 * n + overflow_head(klen) <= INLINE_MAX);
                assert!(overflow_head(klen) + n * OVERFLOW_PAGE >= vlen);
                assert!(overflow_head(klen) + (n - 1) * OVERFLOW_PAGE < vlen);
            }
        }
    }

    #[test]
    fn bounds() {
        assert!(Type::Bytes(1).validate().is_ok());
        assert!(Type::Bytes(1024).validate().is_ok());
        assert!(Type::Bytes(0).validate().is_err());
        assert!(Type::Bytes(1025).validate().is_err());
        assert!(Type::Text(0).validate().is_err());
        assert!(Type::VarBytes(0).validate().is_err());
        assert!(Type::Text(u16::MAX).validate().is_ok());
    }

    #[test]
    fn fits_refuses_what_a_column_cannot_hold() {
        let no = |v: Value<'_>, ty| v.fits(ty, false).is_err();
        let ok = |v: Value<'_>, ty| v.fits(ty, false).is_ok();
        assert!(ok(Value::Uint(255), Type::U8));
        assert!(no(Value::Uint(256), Type::U8));
        assert!(ok(Value::Uint(65_535), Type::U16));
        assert!(no(Value::Uint(65_536), Type::U16));
        assert!(ok(Value::Uint(u64::from(u32::MAX)), Type::U32));
        assert!(no(Value::Uint(u64::from(u32::MAX) + 1), Type::U32));
        assert!(ok(Value::Uint(u64::MAX), Type::U64));
        assert!(no(Value::Int(-1), Type::U64));
        assert!(no(Value::Int(-1), Type::Time));
        assert!(ok(Value::Time(-1), Type::Time));
        assert!(no(Value::Null, Type::Bool));
        assert!(Value::Null.fits(Type::Bool, true).is_ok());
        assert!(ok(Value::Bytes(&[1, 2]), Type::Bytes(2)));
        assert!(no(Value::Bytes(&[1]), Type::Bytes(2)));
        assert!(ok(Value::Bytes(&[1, 2]), Type::VarBytes(2)));
        assert!(no(Value::Bytes(&[1, 2, 3]), Type::VarBytes(2)));
        assert!(ok(Value::Text("ab"), Type::Text(2)));
        assert!(no(Value::Text("é"), Type::Text(1)));
        assert!(no(Value::Text("a\0"), Type::Text(8)));
        assert!(no(Value::Text("a"), Type::VarBytes(8)));
        assert!(ok(Value::Blob(&[0; 32]), Type::Blob));
        assert!(no(Value::Bytes(&[0; 32]), Type::Blob));
    }

    #[test]
    fn key_width_follows_the_encoding_table() {
        assert_eq!(Type::Bool.key_width(false), 1);
        assert_eq!(Type::U16.key_width(false), 2);
        assert_eq!(Type::U32.key_width(false), 4);
        assert_eq!(Type::U64.key_width(false), 8);
        assert_eq!(Type::I64.key_width(false), 8);
        assert_eq!(Type::Time.key_width(false), 8);
        assert_eq!(Type::Bytes(16).key_width(false), 16);
        assert_eq!(Type::Text(1004).key_width(false), 1005);
        assert_eq!(Type::VarBytes(10).key_width(false), 22);
        assert_eq!(Type::Blob.key_width(false), 32);
        assert_eq!(Type::Bytes(16).key_width(true), 17);
        assert_eq!(Type::VarBytes(u16::MAX).key_width(true), 131_073);
        let thread_anchor = [
            (Type::Bytes(16), false),
            (Type::Text(1004), false),
            (Type::Bytes(16), false),
        ];
        assert_eq!(key_max_len(thread_anchor), 1037);
    }

    #[test]
    fn row_width_is_the_bound_and_an_offset() {
        assert_eq!(Type::Text(64).row_width(), 66);
        assert_eq!(Type::VarBytes(1).row_width(), 3);
        assert_eq!(Type::Bytes(16).row_width(), 16);
        assert_eq!(Type::Blob.row_width(), 32);
        assert_eq!(row_max_len([]), 2);
        assert_eq!(row_max_len([Type::Text(65_531)]), ROW_MAX);
        assert_eq!(row_max_len([Type::U8; 9]), 2 + 2 + 9);
    }
}
