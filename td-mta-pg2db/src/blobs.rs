//! The blobs the converted rows name: each a SHA-256 id, its length,
//! how many column values name it, and where its bytes are found again,
//! held in id order for the export's blob section and its index.

use crate::error::Error;
use td_alloc::{Budget, BudgetVec};

/// Where a blob's bytes are: the plan's table and column of a value
/// naming it, and that row's primary key, each part as fixed bytes (a
/// `bytes(N)` as itself, an integer as eight big-endian bytes). Of the
/// values naming one id, the least by table, column and key is kept, so
/// a run reads its bytes again from the same place whatever the order
/// the values were gathered in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Locator {
    pub table: u16,
    pub column: u16,
    pub key: [u8; 32],
    pub key_len: u8,
}

impl Locator {
    pub fn key(&self) -> &[u8] {
        self.key
            .get(..usize::from(self.key_len))
            .unwrap_or_default()
    }
}

/// One blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blob {
    pub id: [u8; 32],
    pub length: u64,
    /// The column values naming it.
    pub refs: u64,
    pub at: Locator,
}

/// The blobs, gathered as the rows name them, then put in id order
/// with their references counted.
pub struct Blobs {
    v: BudgetVec<Blob>,
    settled: bool,
}

impl Blobs {
    pub fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            v: BudgetVec::new(budget)?,
            settled: false,
        })
    }

    /// A column value naming blob `id` of `length` bytes, found at `at`.
    pub fn add(&mut self, id: &[u8; 32], length: u64, at: Locator) -> Result<(), Error> {
        if self.settled {
            return Err(Error::Plan("a blob named after the blobs settled"));
        }
        self.v.try_push(Blob {
            id: *id,
            length,
            refs: 1,
            at,
        })?;
        Ok(())
    }

    /// Put the blobs in id order, one entry an id, its references the
    /// values naming it and its locator the least of theirs. Two values
    /// naming one id with two lengths is refused: SHA-256 gives one id
    /// one content.
    pub fn settle(&mut self) -> Result<(), Error> {
        self.v
            .sort_unstable_by_key(|b| (b.id, b.at.table, b.at.column, b.at.key, b.at.key_len));
        let mut w = 0usize;
        for r in 0..self.v.len() {
            let b = *self.v.get(r).ok_or(Error::Plan("a blob"))?;
            match w.checked_sub(1).and_then(|i| self.v.get_mut(i)) {
                Some(last) if last.id == b.id => {
                    if last.length != b.length {
                        return Err(Error::Blob("blobs", "one id of two lengths", 0));
                    }
                    last.refs = last.refs.saturating_add(1);
                }
                _ => {
                    *self.v.get_mut(w).ok_or(Error::Plan("a blob"))? = b;
                    w += 1;
                }
            }
        }
        self.v.truncate(w);
        self.settled = true;
        Ok(())
    }

    /// The blobs in id order, once settled.
    pub fn all(&self) -> &[Blob] {
        if self.settled {
            &self.v
        } else {
            &[]
        }
    }
}
