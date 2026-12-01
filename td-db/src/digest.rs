//! The canonical digests of a store's logical state (DESIGN.md §17):
//! SHA-256 over a fixed encoding that a correct copy of the store
//! reproduces whatever its pages, addresses and history.
//!
//! [`Canon`] is the encoding, shared with the server's state digest,
//! which knows the schema; [`receipts`] is the receipt digest, which
//! needs none. Integers are big endian; a name or variable value is
//! its length then its bytes; a value is `00` for null or `01` and its
//! typed bytes. Nothing here allocates.

use crate::btree::{Budget, Direction, Start, Step};
use crate::db::Snapshot;
use crate::error::Error;
use crate::io::{Clock, Storage};
use crate::receipt::{RECEIPTS, RECEIPT_EXPIRY};
use crate::types::{Type, Value};
use td_primitives::sha::{Digest, Sha256};

/// The state digest's first bytes.
pub const STATE_TAG: &[u8] = b"td-db state 1\n";
/// The receipt digest's first bytes.
pub const RECEIPTS_TAG: &[u8] = b"td-db receipts 1\n";

/// A digest being built over the canonical encoding.
pub struct Canon {
    h: Sha256,
}

/// A type's code in the encoding.
pub fn type_code(ty: Type) -> (u8, u16) {
    match ty {
        Type::Bool => (1, 0),
        Type::U8 => (2, 0),
        Type::U16 => (3, 0),
        Type::U32 => (4, 0),
        Type::U64 => (5, 0),
        Type::I64 => (6, 0),
        Type::Time => (7, 0),
        Type::Bytes(n) => (8, n),
        Type::VarBytes(n) => (9, n),
        Type::Text(n) => (10, n),
        Type::Blob => (11, 0),
    }
}

impl Canon {
    /// A digest starting with `tag`.
    pub fn new(tag: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(tag);
        Self { h }
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.h.update(b);
    }

    pub fn u8(&mut self, v: u8) {
        self.h.update(&[v]);
    }

    pub fn u16(&mut self, v: u16) {
        self.h.update(&v.to_be_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.h.update(&v.to_be_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.h.update(&v.to_be_bytes());
    }

    /// A name: `len:u16` and its bytes; one longer is refused.
    pub fn name(&mut self, b: &[u8]) -> Result<(), Error> {
        let n = u16::try_from(b.len()).map_err(|_| Error::Invalid("a name past 65,535"))?;
        self.u16(n);
        self.bytes(b);
        Ok(())
    }

    /// A column's type: `code:u8 bound:u16 nullable:u8`.
    pub fn column(&mut self, ty: Type, nullable: bool) {
        let (code, bound) = type_code(ty);
        self.u8(code);
        self.u16(bound);
        self.u8(u8::from(nullable));
    }

    /// A value of a column of `ty`: `00`, or `01` and its bytes, an
    /// unsigned integer at its type's width, a signed one or a time in
    /// eight bytes, `bytes(N)` and a blob id as they are, variable
    /// bytes and text as `len:u32` and the bytes. A value its column
    /// cannot hold is refused.
    pub fn value(&mut self, ty: Type, nullable: bool, v: Value<'_>) -> Result<(), Error> {
        v.fits(ty, nullable).map_err(Error::Invalid)?;
        let bad = Error::Invalid("a value of another type");
        if v.is_null() {
            self.u8(0);
            return Ok(());
        }
        self.u8(1);
        match (ty, v) {
            (Type::Bool, Value::Bool(b)) => self.u8(u8::from(b)),
            (Type::U8, Value::Uint(n)) => self.u8(u8::try_from(n).map_err(|_| bad)?),
            (Type::U16, Value::Uint(n)) => self.u16(u16::try_from(n).map_err(|_| bad)?),
            (Type::U32, Value::Uint(n)) => self.u32(u32::try_from(n).map_err(|_| bad)?),
            (Type::U64, Value::Uint(n)) => self.u64(n),
            (Type::I64, Value::Int(n)) | (Type::Time, Value::Time(n)) => {
                self.bytes(&n.to_be_bytes())
            }
            (Type::Bytes(_), Value::Bytes(b)) => self.bytes(b),
            (Type::VarBytes(_), Value::Bytes(b)) => self.var(b)?,
            (Type::Text(_), Value::Text(t)) => self.var(t.as_bytes())?,
            (Type::Blob, Value::Blob(id)) => self.bytes(id),
            _ => return Err(bad),
        }
        Ok(())
    }

    fn var(&mut self, b: &[u8]) -> Result<(), Error> {
        let n = u32::try_from(b.len()).map_err(|_| Error::Invalid("a value's length"))?;
        self.u32(n);
        self.bytes(b);
        Ok(())
    }

    pub fn finish(self) -> [u8; 32] {
        self.h.finalize()
    }
}

/// Rows a digest reads at a time: a bounded call, resumed.
const STEP_ROWS: u64 = 4096;

/// Feed every row of `tree` in key order to `f`, through `snap`, a
/// bounded cursor step at a time; a tree that does not exist has none.
pub fn each_row<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    tree: u32,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<u64, Error> {
    if snap.tree_info(tree)?.is_none() {
        return Ok(0);
    }
    let mut c = snap.cursor(tree, Direction::Forward, Start::Edge)?;
    let mut rows = 0u64;
    let mut failed = None;
    loop {
        let mut budget = Budget {
            rows: STEP_ROWS,
            pages: u64::MAX,
        };
        let step = c.next(&mut budget, |k, v| match f(k, v) {
            Ok(()) => {
                rows += 1;
                true
            }
            Err(e) => {
                failed = Some(e);
                false
            }
        })?;
        if let Some(e) = failed {
            return Err(e);
        }
        if step == Step::Done {
            return Ok(rows);
        }
    }
}

/// The receipt digest (DESIGN.md §17): [`RECEIPTS_TAG`], then for the
/// receipts tree and the expiry tree in turn its id (`u32`) and each
/// row in key order as `01`, `klen:u16` and the key, `vlen:u32` and
/// the value, then `00`. The horizon is the receipts tree's row under
/// the all-zero key, so it is included. A tree never created reads as
/// empty.
pub fn receipts<S: Storage, C: Clock>(snap: &Snapshot<'_, S, C>) -> Result<[u8; 32], Error> {
    let mut c = Canon::new(RECEIPTS_TAG);
    for tree in [RECEIPTS, RECEIPT_EXPIRY] {
        c.u32(tree);
        each_row(snap, tree, |k, v| {
            c.u8(1);
            c.name(k)?;
            c.u32(u32::try_from(v.len()).map_err(|_| Error::Invalid("a value"))?);
            c.bytes(v);
            Ok(())
        })?;
        c.u8(0);
    }
    Ok(c.finish())
}

/// Hex of a digest, for text reports.
pub fn hex(d: &[u8; 32], out: &mut [u8; 64]) {
    const H: &[u8; 16] = b"0123456789abcdef";
    for (i, b) in d.iter().enumerate() {
        if let Some(o) = out.get_mut(2 * i..2 * i + 2) {
            o.copy_from_slice(&[
                H.get(usize::from(b >> 4)).copied().unwrap_or(b'0'),
                H.get(usize::from(b & 15)).copied().unwrap_or(b'0'),
            ]);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn of(f: impl FnOnce(&mut Canon)) -> [u8; 32] {
        let mut c = Canon::new(b"t");
        f(&mut c);
        c.finish()
    }

    #[test]
    fn values_encode_canonically_by_type() {
        let mut seen = std::collections::BTreeSet::new();
        // Each encoding differs from the others and is held to its
        // bytes: the type's width, a variable value's length.
        let cases: Vec<(Type, bool, Value<'_>, Vec<u8>)> = vec![
            (Type::Bool, false, Value::Bool(true), vec![1, 1]),
            (Type::U8, false, Value::Uint(7), vec![1, 7]),
            (Type::U16, false, Value::Uint(7), vec![1, 0, 7]),
            (Type::U32, false, Value::Uint(7), vec![1, 0, 0, 0, 7]),
            (
                Type::U64,
                false,
                Value::Uint(7),
                vec![1, 0, 0, 0, 0, 0, 0, 0, 7],
            ),
            (
                Type::I64,
                false,
                Value::Int(-1),
                vec![1, 255, 255, 255, 255, 255, 255, 255, 255],
            ),
            (
                Type::Time,
                false,
                Value::Time(2),
                vec![1, 0, 0, 0, 0, 0, 0, 0, 2],
            ),
            (
                Type::Bytes(2),
                false,
                Value::Bytes(b"ab"),
                vec![1, b'a', b'b'],
            ),
            (
                Type::VarBytes(9),
                false,
                Value::Bytes(b"ab"),
                vec![1, 0, 0, 0, 2, b'a', b'b'],
            ),
            (
                Type::Text(9),
                false,
                Value::Text("ab"),
                vec![1, 0, 0, 0, 2, b'a', b'b'],
            ),
            (Type::Text(9), true, Value::Null, vec![0]),
        ];
        for (ty, nullable, v, bytes) in cases {
            let a = of(|c| c.value(ty, nullable, v).unwrap());
            assert_eq!(a, of(|c| c.bytes(&bytes)), "{ty:?}");
            seen.insert(a);
        }
        let id = [9u8; 32];
        let mut want = vec![1];
        want.extend_from_slice(&id);
        assert_eq!(
            of(|c| c.value(Type::Blob, false, Value::Blob(&id)).unwrap()),
            of(|c| c.bytes(&want))
        );
        // A value its column cannot hold is refused.
        let mut c = Canon::new(b"t");
        assert!(c.value(Type::U8, false, Value::Uint(256)).is_err());
        assert!(c.value(Type::U8, false, Value::Null).is_err());
        assert!(c.value(Type::Text(1), false, Value::Text("ab")).is_err());
        assert!(c.value(Type::U64, false, Value::Int(1)).is_err());
        let mut out = [0u8; 64];
        hex(&[0xab; 32], &mut out);
        assert_eq!(&out[..4], b"abab");
    }
}
