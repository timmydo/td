//! Receipts (DESIGN.md §12): what the engine keeps per (role, `op_id`)
//! so that a resend, a `Resolve` or maintenance can answer from it, as
//! ordinary rows of two engine trees.
//!
//! ```text
//! receipts (tree 3)  key role:u16be op_id[16] part:u8
//!   part 0  status:u8 digest[32] commit_seq:u64 expires_ms:u64
//!           schema_version:u64 result_len:u16 n:u16 statement:u32*n
//!   part p  result bytes [(p-1)*3968, p*3968), p = 1..=5
//!   role 0, op_id 0, part 0: the receipt horizon, u64
//! expiry (tree 6)    key expires_ms:u64be role:u16be op_id[16], empty
//! ```
//!
//! Values are little endian; keys big endian, so that they sort. A
//! result is split because a row holds at most 4,000 key and value
//! bytes (DESIGN.md §8).

use crate::bytes::{array, put, put_u16, put_u32, put_u64, u16_at, u32_at, u64_at};
use crate::checksum::sha256_parts;
use crate::error::{Corrupt, Error};
use crate::log::{Op, MAX_RESULT};

/// The receipts tree and the tree ordering receipts by expiry.
pub const RECEIPTS: u32 = 3;
pub const RECEIPT_EXPIRY: u32 = 6;
/// The furthest ahead an expiry may be, and a fence's lifetime.
pub const DAY_MS: u64 = 86_400_000;
/// How long past its expiry a receipt is kept.
pub const GRACE_MS: u64 = 3_600_000;
/// Statement ids one receipt lists: one a call, as a transaction
/// carries at most 520 (DESIGN.md §12).
pub const MAX_STATEMENTS: usize = 520;
/// Receipts one maintenance step deletes.
pub const MAINTENANCE_RECEIPTS: usize = 1024;
/// Result bytes per part row.
pub const CHUNK: usize = 3968;
/// Part rows a result takes at most.
pub const MAX_PARTS: usize = MAX_RESULT.div_ceil(CHUNK);
pub const KEY: usize = 19;
pub const EXPIRY_KEY: usize = 26;
const HEAD_FIXED: usize = 1 + 32 + 8 + 8 + 8 + 2 + 2;
pub const HEAD_MAX: usize = HEAD_FIXED + 4 * MAX_STATEMENTS;
// The head is one row: 2,141 bytes at most and its key.
const _: () = assert!(KEY + HEAD_MAX <= crate::page::INLINE_MAX);

/// No receipt requested.
pub const NO_OP_ID: [u8; 16] = [0; 16];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Committed,
    /// A `Resolve` fence: the operation never applied and never will.
    Abandoned,
}

/// The request digest: SHA-256 over the role id, the store epoch, the
/// expiry and the canonical request bytes. The expiry is part of an
/// operation's identity: a resend under another one is another request.
pub fn digest(role: u16, epoch: &[u8; 16], expires_ms: u64, request: &[u8]) -> [u8; 32] {
    sha256_parts(&[
        &role.to_be_bytes(),
        epoch,
        &expires_ms.to_be_bytes(),
        request,
    ])
}

/// A fence's digest: the expiry of the operation it fences, the
/// `Resolve`'s, little endian, then zeros.
pub fn fence_digest(fenced_ms: u64) -> [u8; 32] {
    let mut d = [0; 32];
    let _ = put_u64(&mut d, 0, fenced_ms);
    d
}

pub fn key(role: u16, op_id: &[u8; 16], part: u8) -> [u8; KEY] {
    let mut k = [0; KEY];
    let _ = put(&mut k, 0, &role.to_be_bytes());
    let _ = put(&mut k, 2, op_id);
    let _ = put(&mut k, 18, &[part]);
    k
}

/// The reserved key holding the receipt horizon.
pub const HORIZON_KEY: [u8; KEY] = [0; KEY];

pub fn expiry_key(expires_ms: u64, role: u16, op_id: &[u8; 16]) -> [u8; EXPIRY_KEY] {
    let mut k = [0; EXPIRY_KEY];
    let _ = put(&mut k, 0, &expires_ms.to_be_bytes());
    let _ = put(&mut k, 8, &role.to_be_bytes());
    let _ = put(&mut k, 10, op_id);
    k
}

fn bad() -> Error {
    Error::corrupt("receipt", Corrupt::NO_BLOCK)
}

/// `(expires_ms, role, op_id)` of an expiry key.
pub fn parse_expiry_key(k: &[u8]) -> Result<(u64, u16, [u8; 16]), Error> {
    if k.len() != EXPIRY_KEY {
        return Err(bad());
    }
    let expires = array(k, 0).map(u64::from_be_bytes).ok_or_else(bad)?;
    let role = array(k, 8).map(u16::from_be_bytes).ok_or_else(bad)?;
    Ok((expires, role, array(k, 10).ok_or_else(bad)?))
}

/// `(role, op_id, part)` of a receipts key.
pub fn parse_key(k: &[u8]) -> Result<(u16, [u8; 16], u8), Error> {
    if k.len() != KEY {
        return Err(bad());
    }
    let role = array(k, 0).map(u16::from_be_bytes).ok_or_else(bad)?;
    let part = k.get(18).copied().ok_or_else(bad)?;
    Ok((role, array(k, 2).ok_or_else(bad)?, part))
}

pub fn decode_horizon(v: &[u8]) -> Result<u64, Error> {
    if v.len() != 8 {
        return Err(bad());
    }
    u64_at(v, 0).ok_or_else(bad)
}

/// A receipt's first row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub status: Status,
    pub digest: [u8; 32],
    pub commit_seq: u64,
    pub expires_ms: u64,
    pub schema_version: u64,
    pub result_len: u16,
    statements: [u32; MAX_STATEMENTS],
    n: u16,
}

impl Head {
    pub fn new(
        status: Status,
        digest: [u8; 32],
        commit_seq: u64,
        expires_ms: u64,
        schema_version: u64,
        statements: &[u32],
        result_len: usize,
    ) -> Result<Self, Error> {
        if statements.len() > MAX_STATEMENTS {
            return Err(Error::Invalid("more than 520 statements"));
        }
        if result_len > MAX_RESULT {
            return Err(Error::Invalid("result too large"));
        }
        let mut ids = [0; MAX_STATEMENTS];
        for (d, s) in ids.iter_mut().zip(statements) {
            *d = *s;
        }
        Ok(Self {
            status,
            digest,
            commit_seq,
            expires_ms,
            schema_version,
            result_len: u16::try_from(result_len).map_err(|_| Error::Invalid("result"))?,
            statements: ids,
            n: u16::try_from(statements.len()).map_err(|_| Error::Invalid("statements"))?,
        })
    }

    /// The expiry of the operation this receipt is for: a committed
    /// one's own, a fence's the expiry its `Resolve` carried, which
    /// its digest holds (DESIGN.md §12).
    pub fn operation_expiry(&self) -> u64 {
        match self.status {
            Status::Committed => self.expires_ms,
            Status::Abandoned => u64_at(&self.digest, 0).unwrap_or(0),
        }
    }

    pub fn statements(&self) -> &[u32] {
        self.statements
            .get(..usize::from(self.n))
            .unwrap_or_default()
    }

    /// Part rows after the head.
    pub fn parts(&self) -> usize {
        usize::from(self.result_len).div_ceil(CHUNK)
    }

    pub fn encoded_len(&self) -> usize {
        HEAD_FIXED + 4 * usize::from(self.n)
    }

    fn encode(&self, out: &mut [u8; HEAD_MAX]) -> Option<usize> {
        let status = match self.status {
            Status::Committed => 0,
            Status::Abandoned => 1,
        };
        put(out, 0, &[status])?;
        put(out, 1, &self.digest)?;
        put_u64(out, 33, self.commit_seq)?;
        put_u64(out, 41, self.expires_ms)?;
        put_u64(out, 49, self.schema_version)?;
        put_u16(out, 57, self.result_len)?;
        put_u16(out, 59, self.n)?;
        for (i, s) in self.statements().iter().enumerate() {
            put_u32(out, HEAD_FIXED + 4 * i, *s)?;
        }
        Some(self.encoded_len())
    }

    pub fn decode(v: &[u8]) -> Result<Self, Error> {
        let status = match v.first() {
            Some(0) => Status::Committed,
            Some(1) => Status::Abandoned,
            _ => return Err(bad()),
        };
        let n = u16_at(v, 59).ok_or_else(bad)?;
        let result_len = u16_at(v, 57).ok_or_else(bad)?;
        if usize::from(n) > MAX_STATEMENTS
            || usize::from(result_len) > MAX_RESULT
            || v.len() != HEAD_FIXED + 4 * usize::from(n)
        {
            return Err(bad());
        }
        let mut statements = [0; MAX_STATEMENTS];
        for (i, s) in statements.iter_mut().take(usize::from(n)).enumerate() {
            *s = u32_at(v, HEAD_FIXED + 4 * i).ok_or_else(bad)?;
        }
        Ok(Self {
            status,
            digest: array(v, 1).ok_or_else(bad)?,
            commit_seq: u64_at(v, 33).ok_or_else(bad)?,
            expires_ms: u64_at(v, 41).ok_or_else(bad)?,
            schema_version: u64_at(v, 49).ok_or_else(bad)?,
            result_len,
            statements,
            n,
        })
    }
}

/// The rows one receipt writes, built on the stack.
pub struct Rows<'a> {
    role: u16,
    op_id: [u8; 16],
    head: [u8; HEAD_MAX],
    head_len: usize,
    expiry: [u8; EXPIRY_KEY],
    parts: [[u8; KEY]; MAX_PARTS + 1],
    result: &'a [u8],
}

impl<'a> Rows<'a> {
    pub fn new(role: u16, op_id: &[u8; 16], head: &Head, result: &'a [u8]) -> Result<Self, Error> {
        if result.len() != usize::from(head.result_len) {
            return Err(Error::Invalid("result length"));
        }
        let mut bytes = [0; HEAD_MAX];
        let head_len = head.encode(&mut bytes).ok_or(Error::Invalid("receipt"))?;
        let mut parts = [[0; KEY]; MAX_PARTS + 1];
        for (p, k) in (0u8..).zip(parts.iter_mut()) {
            *k = key(role, op_id, p);
        }
        Ok(Self {
            role,
            op_id: *op_id,
            head: bytes,
            head_len,
            expiry: expiry_key(head.expires_ms, role, op_id),
            parts,
            result,
        })
    }

    pub fn role(&self) -> u16 {
        self.role
    }

    pub fn op_id(&self) -> &[u8; 16] {
        &self.op_id
    }

    /// Each row as a put, the head first and the expiry entry last.
    pub fn each(&self, mut f: impl FnMut(Op<'_>) -> Result<(), Error>) -> Result<(), Error> {
        let head = self
            .head
            .get(..self.head_len)
            .ok_or(Error::Invalid("receipt"))?;
        let mut keys = self.parts.iter();
        let k = keys.next().ok_or(Error::Invalid("receipt"))?;
        f(Op::Put {
            tree: RECEIPTS,
            key: k,
            value: head,
        })?;
        for (k, chunk) in keys.zip(self.result.chunks(CHUNK)) {
            f(Op::Put {
                tree: RECEIPTS,
                key: k,
                value: chunk,
            })?;
        }
        f(Op::Put {
            tree: RECEIPT_EXPIRY,
            key: &self.expiry,
            value: &[],
        })
    }

    /// Log bytes of the rows.
    pub fn encoded_len(&self) -> usize {
        let mut n = 0;
        let _ = self.each(|op| {
            n += op.encoded_len().unwrap_or(0);
            Ok(())
        });
        n
    }
}

/// Log bytes of creating the two receipt trees.
pub const TREES_LEN: usize = 2 * 6;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip_and_sort() {
        let result: Vec<u8> = (0..MAX_RESULT).map(|i| i as u8).collect();
        let head = Head::new(
            Status::Committed,
            [7; 32],
            9,
            1_000,
            3,
            &[5, 6],
            result.len(),
        )
        .unwrap();
        let rows = Rows::new(4, &[1; 16], &head, &result).unwrap();
        let mut got = Vec::new();
        rows.each(|op| {
            got.push(op.encoded_len().unwrap());
            if let Op::Put { tree, key, value } = op {
                assert!(key.len() + value.len() <= crate::page::INLINE_MAX);
                if tree == RECEIPTS {
                    let (role, op_id, part) = parse_key(key).unwrap();
                    assert_eq!((role, op_id), (4, [1; 16]));
                    if part == 0 {
                        assert_eq!(Head::decode(value).unwrap(), head);
                    } else {
                        let at = (usize::from(part) - 1) * CHUNK;
                        assert_eq!(value, &result[at..(at + CHUNK).min(result.len())]);
                    }
                } else {
                    assert_eq!(parse_expiry_key(key).unwrap(), (1_000, 4, [1; 16]));
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 2 + MAX_PARTS);
        assert_eq!(rows.encoded_len(), got.iter().sum::<usize>());
        assert_eq!(head.parts(), MAX_PARTS);
        assert_eq!(head.statements(), &[5, 6]);
        // Expiry keys sort by expiry first; receipts keys by role.
        assert!(expiry_key(1, 9, &[9; 16]) < expiry_key(2, 1, &[0; 16]));
        assert!(key(1, &[9; 16], 5) < key(2, &[0; 16], 0));
        assert_eq!(HORIZON_KEY, key(0, &NO_OP_ID, 0));
        assert!(Head::decode(&[2; HEAD_FIXED]).is_err());
        assert!(Head::new(
            Status::Committed,
            [0; 32],
            0,
            0,
            0,
            &[0; MAX_STATEMENTS + 1],
            0
        )
        .is_err());
        let most = [7; MAX_STATEMENTS];
        let full = Head::new(Status::Committed, [0; 32], 0, 0, 0, &most, 0).unwrap();
        let rows = Rows::new(4, &[1; 16], &full, &[]).unwrap();
        let mut heads = 0;
        rows.each(|op| {
            if let Op::Put {
                tree: RECEIPTS,
                key,
                value,
            } = op
            {
                assert_eq!(
                    (key.len() + value.len(), Head::decode(value).unwrap()),
                    (KEY + HEAD_MAX, full)
                );
                heads += 1;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(heads, 1);
        assert_ne!(digest(1, &[0; 16], 5, b"a"), digest(2, &[0; 16], 5, b"a"));
        assert_ne!(digest(1, &[0; 16], 5, b"a"), digest(1, &[1; 16], 5, b"a"));
        assert_ne!(digest(1, &[0; 16], 5, b"a"), digest(1, &[0; 16], 6, b"a"));
        assert_ne!(digest(1, &[0; 16], 5, b"a"), digest(1, &[0; 16], 5, b"b"));
    }
}
