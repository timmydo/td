#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-db's column types and the worst-case widths their encodings take
//! (`td-db/DESIGN.md` §9, §13), and the tallest tree (§8): the one
//! definition the engine's codec and B+tree, td-db-client's schema
//! compiler and td-db-plan's bounds all use. The codec itself, which
//! writes and reads those bytes, stays in td-db.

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
/// The tallest tree: a get reads at most this many pages.
pub const MAX_HEIGHT: usize = 8;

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
