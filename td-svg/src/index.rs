//! What was read for a node, kept by the node and, when it read a
//! percentage, the viewport (DESIGN.md §7): an open-addressed table whose
//! every probe is charged, so a lookup is never a scan of its entries.

use crate::{Error, Work};
use td_alloc::{Budget, BudgetVec};
use td_html::document::NodeId;

/// A node, and the size of each axis of the viewport what was read for
/// it depends on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Key {
    node: u32,
    width: u32,
    height: u32,
}

impl Key {
    /// `node`'s, of `viewport`'s width if `axes` has 1 and its height if
    /// it has 2.
    pub(crate) fn of(node: NodeId, (w, h): (f32, f32), axes: u8) -> Self {
        // A viewport's size is finite, so no viewport has NaN's bits.
        let axis = |read: bool, size: f32| if read { size.to_bits() } else { u32::MAX };
        let (width, height) = (axis(axes & 1 != 0, w), axis(axes & 2 != 0, h));
        Self {
            node: u32::try_from(node.index()).unwrap_or(u32::MAX),
            width,
            height,
        }
    }

    fn hash(self) -> u64 {
        let mix = |mut x: u64| {
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        let packed = u64::from(self.node) | (u64::from(self.width) << 32);
        mix(packed ^ mix(u64::from(self.height)))
    }
}

pub(crate) struct Index<V> {
    entries: BudgetVec<(Key, V)>,
    /// Each an entry's index plus one; zero is empty. At most half full.
    slots: BudgetVec<u32>,
}

impl<V: Copy> Index<V> {
    pub(crate) fn new(memory: &Budget) -> Result<Self, Error> {
        Ok(Self {
            entries: BudgetVec::new(memory).map_err(|_| Error::Memory)?,
            slots: BudgetVec::new(memory).map_err(|_| Error::Memory)?,
        })
    }

    /// The slot `key` is in, else the empty one it would go in.
    fn probe(slots: &[u32], entries: &[(Key, V)], key: Key, work: &Work) -> Result<usize, Error> {
        let mask = slots.len().saturating_sub(1);
        let mut at = key.hash() as usize & mask;
        for _ in 0..slots.len() {
            work.charge(1)?;
            match slots.get(at).copied() {
                Some(0) | None => return Ok(at),
                Some(entry) => {
                    let index = entry as usize - 1;
                    if entries.get(index).is_some_and(|(k, _)| *k == key) {
                        return Ok(at);
                    }
                }
            }
            at = (at + 1) & mask;
        }
        Ok(at)
    }

    pub(crate) fn get(&self, key: Key, work: &Work) -> Result<Option<V>, Error> {
        if self.slots.is_empty() {
            return Ok(None);
        }
        let at = Self::probe(&self.slots, &self.entries, key, work)?;
        Ok(match self.slots.get(at).copied() {
            Some(entry) if entry != 0 => self.entries.get(entry as usize - 1).map(|(_, v)| *v),
            _ => None,
        })
    }

    /// `value` under `key`, which `get` found no entry for.
    pub(crate) fn put(
        &mut self,
        memory: &Budget,
        key: Key,
        value: V,
        work: &Work,
    ) -> Result<(), Error> {
        let entry = u32::try_from(self.entries.len() + 1).map_err(|_| Error::Memory)?;
        if (self.entries.len() + 1) * 2 > self.slots.len() {
            let size = (self.slots.len() * 2).max(16);
            let mut slots = BudgetVec::filled(memory, size, 0).map_err(|_| Error::Memory)?;
            for (index, (k, _)) in self.entries.iter().enumerate() {
                let at = Self::probe(&slots, &self.entries, *k, work)?;
                if let Some(slot) = slots.get_mut(at) {
                    *slot = index as u32 + 1;
                }
            }
            self.slots = slots;
        }
        let at = Self::probe(&self.slots, &self.entries, key, work)?;
        self.entries
            .try_push((key, value))
            .map_err(|_| Error::Memory)?;
        if let Some(slot) = self.slots.get_mut(at) {
            *slot = entry;
        }
        Ok(())
    }
}
