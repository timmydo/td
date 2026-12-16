//! Map, Set and weak collection data (§24). Each slot stores an entry in insertion
//! order and, independently, the head of one hash bucket. Links are
//! one-based indices, newest first. Only growth and compaction move entries.
use super::{Fault, Heap, Termination};
use crate::value::Value;
use td_alloc::{Budget, BudgetVec};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Map,
    Set,
    WeakMap,
    WeakSet,
}

impl Kind {
    pub(crate) fn map(self) -> bool {
        matches!(self, Self::Map | Self::WeakMap)
    }

    pub(crate) fn weak(self) -> bool {
        matches!(self, Self::WeakMap | Self::WeakSet)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Slot {
    pub(super) key: Value,
    pub(super) value: Value,
    // Weak tables cannot be iterated. The collector borrows their
    // serial word to link entries waiting on the same key.
    pub(super) serial: u64,
    head: u32,
    link: u32,
}

const EMPTY: Slot = Slot {
    key: Value::HOLE,
    value: Value::UNDEFINED,
    serial: 0,
    head: 0,
    link: 0,
};

pub(crate) struct Collection {
    pub(crate) kind: Kind,
    pub(super) scanned: bool,
    slots: BudgetVec<Slot>,
    pub(super) used: u32,
    live: u32,
    serial: u64,
}

impl Collection {
    pub(crate) fn new(budget: &Budget, kind: Kind) -> Result<Self, Termination> {
        Ok(Self {
            kind,
            scanned: false,
            slots: BudgetVec::new(budget)?,
            used: 0,
            live: 0,
            serial: 0,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.live as usize
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter().take(self.used as usize)
    }

    pub(super) fn entry_mut(&mut self, index: u32) -> Option<&mut Slot> {
        self.slots
            .get_mut(index as usize)
            .filter(|_| index < self.used)
    }

    pub(super) fn edge(&self, i: usize) -> Option<Value> {
        let slot = self.slots.get(i / 2)?;
        Some(if i.is_multiple_of(2) {
            slot.key
        } else {
            slot.value
        })
    }

    pub(super) fn edges(&self) -> usize {
        (self.used as usize).saturating_mul(2)
    }

    fn bucket(&self, hash: [u64; 2], key: Value) -> usize {
        Heap::value_hash(hash, key) as usize & self.slots.len().saturating_sub(1)
    }

    // The second index, if present, owns the link to this entry.
    fn find(&self, hash: [u64; 2], key: Value) -> Option<(usize, Option<usize>)> {
        let mut previous = None;
        let mut next = self.slots.get(self.bucket(hash, key))?.head;
        while let Some(index) = next.checked_sub(1) {
            let entry = self.slots.get(index as usize)?;
            if entry.key == key {
                return Some((index as usize, previous));
            }
            if entry.link >= next {
                return None;
            }
            previous = Some(index as usize);
            next = entry.link;
        }
        None
    }

    pub(crate) fn get(&self, hash: [u64; 2], key: Value) -> Option<Value> {
        self.slots.get(self.find(hash, key)?.0).map(|s| s.value)
    }

    pub(crate) fn delete(&mut self, hash: [u64; 2], key: Value) -> Result<bool, Termination> {
        let Some((i, previous)) = self.find(hash, key) else {
            return Ok(false);
        };
        let slot = self.slots.get_mut(i).ok_or(Fault::Corrupt)?;
        slot.key = Value::HOLE;
        slot.value = Value::UNDEFINED;
        // Unlink now so repeatedly re-adding one key cannot grow a
        // chain of dead entries between rebuilds.
        let link = core::mem::take(&mut slot.link);
        if let Some(prev) = previous {
            self.slots.get_mut(prev).ok_or(Fault::Corrupt)?.link = link;
        } else {
            let bucket = self.bucket(hash, key);
            self.slots.get_mut(bucket).ok_or(Fault::Corrupt)?.head = link;
        }
        self.live = self.live.checked_sub(1).ok_or(Fault::Corrupt)?;
        Ok(true)
    }

    pub(crate) fn clear(&mut self) {
        // Release the peak charge when possible. Clearing must still
        // work if the budget refuses a replacement vector.
        if let Ok(empty) = BudgetVec::new(self.slots.budget()) {
            self.slots = empty;
        } else {
            self.slots.clear();
        }
        self.live = 0;
        self.used = 0;
    }

    // A cursor names the next insertion, never a physical slot. Deleting
    // a key and adding it again must make it visible again.
    pub(crate) fn position(&self, cursor: u64) -> Option<usize> {
        let entries = self.slots.get(..self.used as usize)?;
        if self.used == 0 {
            return Some(0);
        }
        let first = entries.first()?.serial;
        if self.serial.checked_sub(first) == Some(u64::from(self.used)) {
            return usize::try_from(cursor.saturating_sub(first)).ok();
        }
        Some(entries.partition_point(|s| s.serial < cursor))
    }

    pub(crate) fn at(&self, i: usize) -> Option<(u64, Value, Value)> {
        if i >= self.used as usize {
            return None;
        }
        let e = self.slots.get(i)?;
        Some((e.serial, e.key, e.value))
    }

    fn append(
        &mut self,
        hash: [u64; 2],
        key: Value,
        value: Value,
        serial: u64,
    ) -> Result<(), Termination> {
        let at = self.used;
        let next = at.checked_add(1).ok_or(Fault::CounterOverflow)?;
        let bucket = self.bucket(hash, key);
        let head = &mut self.slots.get_mut(bucket).ok_or(Fault::Corrupt)?.head;
        let link = core::mem::replace(head, next);
        let slot = self.slots.get_mut(at as usize).ok_or(Fault::Corrupt)?;
        *slot = Slot {
            key,
            value,
            serial,
            link,
            head: slot.head,
        };
        self.used = next;
        Ok(())
    }

    pub(crate) fn rebuild_work(&self) -> u32 {
        if self.used as usize == self.slots.len() {
            self.used
        } else {
            0
        }
    }

    fn rebuild(&mut self, hash: [u64; 2]) -> Result<(), Termination> {
        let old = self.used;
        if self.live > old / 2 || old == 0 {
            let size = old.checked_mul(2).ok_or(Fault::CounterOverflow)?.max(4) as usize;
            self.slots
                .try_reserve_exact(size.saturating_sub(self.slots.len()))?;
            while self.slots.len() < size {
                self.slots
                    .push_within_capacity(EMPTY)
                    .map_err(|_| Fault::Corrupt)?;
            }
        }
        for s in self.slots.iter_mut() {
            s.head = 0;
        }
        self.compact(hash)
    }

    pub(super) fn finish_pruning(&mut self, hash: [u64; 2]) -> Result<(), Termination> {
        self.scanned = false;
        if self.used == 0 || self.live > self.used / 2 {
            return Ok(());
        }
        if self.live == 0 {
            self.clear();
            return Ok(());
        }
        // Buckets did not move. Clear only the occupied heads so
        // compaction costs the entries scanned, even after a peak.
        for i in 0..self.used {
            let key = self.slots.get(i as usize).ok_or(Fault::Corrupt)?.key;
            if key != Value::HOLE {
                let bucket = self.bucket(hash, key);
                self.slots.get_mut(bucket).ok_or(Fault::Corrupt)?.head = 0;
            }
        }
        self.compact(hash)
    }

    fn compact(&mut self, hash: [u64; 2]) -> Result<(), Termination> {
        let old = self.used;
        self.used = 0;
        for i in 0..old {
            let slot = self.slots.get_mut(i as usize).ok_or(Fault::Corrupt)?;
            let entry = *slot;
            slot.key = Value::HOLE;
            slot.value = Value::UNDEFINED;
            if entry.key != Value::HOLE {
                self.append(hash, entry.key, entry.value, entry.serial)?;
            }
        }
        Ok(())
    }

    pub(crate) fn put(
        &mut self,
        hash: [u64; 2],
        key: Value,
        value: Value,
    ) -> Result<(), Termination> {
        let value = if self.kind.map() { value } else { key };
        if let Some((i, _)) = self.find(hash, key) {
            self.slots.get_mut(i).ok_or(Fault::Corrupt)?.value = value;
            return Ok(());
        }
        let serial = if self.kind.weak() {
            0
        } else {
            self.serial.checked_add(1).ok_or(Fault::CounterOverflow)?
        };
        if self.used as usize == self.slots.len() {
            self.rebuild(hash)?;
        }
        self.append(hash, key, value, self.serial)?;
        self.serial = serial;
        self.live = self.live.checked_add(1).ok_or(Fault::CounterOverflow)?;
        Ok(())
    }

    pub(super) fn valid(&self, hash: [u64; 2]) -> bool {
        let mut count = 0;
        let mut previous = None;
        for (i, entry) in self.entries().enumerate() {
            if self.kind.weak() {
                if entry.serial != 0
                    || (entry.key != Value::HOLE
                        && entry.key.object().is_none()
                        && entry.key.symbol().is_none())
                {
                    return false;
                }
            } else if previous.is_some_and(|p| p >= entry.serial) || entry.serial >= self.serial {
                return false;
            }
            if entry.link as usize > i {
                return false;
            }
            previous = Some(entry.serial);
            if entry.key == Value::HOLE {
                if entry.value != Value::UNDEFINED || entry.link != 0 {
                    return false;
                }
            } else {
                if entry.key == Value::number(-0.0)
                    || self.find(hash, entry.key).map(|p| p.0) != Some(i)
                    || (!self.kind.map() && entry.key != entry.value)
                {
                    return false;
                }
                count += 1;
            }
        }
        if self.scanned
            || (self.kind.weak() && self.serial != 0)
            || count != self.live
            || self.used as usize > self.slots.len()
            || (!self.slots.is_empty() && !self.slots.len().is_power_of_two())
        {
            return false;
        }
        // Each link strictly decreases. Check every bucket also in the
        // other direction, including buckets that should be empty.
        let mut left = self.live;
        for (bucket, slot) in self.slots.iter().enumerate() {
            let mut next = slot.head;
            while let Some(i) = next.checked_sub(1) {
                let Some(entry) = self.slots.get(i as usize) else {
                    return false;
                };
                if left == 0
                    || i >= self.used
                    || entry.key == Value::HOLE
                    || self.bucket(hash, entry.key) != bucket
                {
                    return false;
                }
                left -= 1;
                next = entry.link;
            }
        }
        left == 0
    }
}
