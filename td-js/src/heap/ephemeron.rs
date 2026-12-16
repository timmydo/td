//! Weak collections (§24.3–4). Tracing a WeakMap links each unresolved
//! entry to its key. Marking the key makes those entries ready to trace.
//! A reverse chain of keys thus costs one visit per entry, and a cycle
//! through values alone never starts marking itself.

use super::collection::{Collection, Kind, Slot};
use super::object::Class;
use super::{Fault, Heap, Termination};
use crate::value::Value;

/// Table arena index in the upper half and one-based slot in the lower.
/// Neither arena nor table moves an entry until marking has finished.
#[derive(Clone, Copy, Default)]
pub(super) struct Link(u64);

impl Link {
    pub(super) fn empty(self) -> bool {
        self.0 == 0
    }

    fn entry(self, heap: &mut Heap) -> Result<&mut Slot, Termination> {
        let table = (self.0 >> 32) as u32;
        let index = (self.0 as u32).checked_sub(1).ok_or(Fault::Corrupt)?;
        heap.weak_table(table)?
            .entry_mut(index)
            .ok_or(Fault::Corrupt.into())
    }
}

impl Heap {
    fn weak_table(&mut self, table: u32) -> Result<&mut Collection, Termination> {
        match &mut self.objects.live_at_mut(table).ok_or(Fault::Corrupt)?.class {
            Class::Collection(t) if t.kind.weak() => Ok(t),
            _ => Err(Fault::Corrupt.into()),
        }
    }

    fn marked_key(&self, key: Value) -> Result<bool, Termination> {
        self.check(key)?;
        if let Some(o) = key.object() {
            Ok(self.objects.is_marked(o.0.index))
        } else {
            let s = key.symbol().ok_or(Fault::Corrupt)?;
            Ok(self.symbols.is_marked(s.0.index))
        }
    }

    pub(super) fn trace_weak(&mut self, table: u32) -> Result<(), Termination> {
        let t = self.weak_table(table)?;
        // A mark-stack rescan must never link an entry twice.
        if t.kind == Kind::WeakSet || t.scanned {
            return Ok(());
        }
        t.scanned = true;
        for i in 0..t.used {
            let slot = *self.weak_table(table)?.entry_mut(i).ok_or(Fault::Corrupt)?;
            let key = slot.key;
            if key == Value::HOLE {
                continue;
            }
            if self.marked_key(key)? {
                self.mark_value(slot.value)?;
                continue;
            }
            let waiting = if let Some(o) = key.object() {
                &mut self.objects.get_mut(o.0).ok_or(Fault::Corrupt)?.waiting
            } else {
                let s = key.symbol().ok_or(Fault::Corrupt)?;
                &mut self.symbols.get_mut(s.0).ok_or(Fault::Corrupt)?.waiting
            };
            let slot = i.checked_add(1).ok_or(Fault::Corrupt)?;
            let link = Link((u64::from(table) << 32) | u64::from(slot));
            let next = core::mem::replace(waiting, link);
            link.entry(self)?.serial = next.0;
        }
        Ok(())
    }

    // Move this key's entries to the work list. Marking their values
    // here could recurse through an arbitrary chain of symbol keys.
    pub(super) fn wake(&mut self, mut waiting: Link) -> Result<(), Termination> {
        while !waiting.empty() {
            let next = self.ready;
            self.ready = waiting;
            waiting = Link(core::mem::replace(&mut waiting.entry(self)?.serial, next.0));
        }
        Ok(())
    }

    pub(super) fn ready_value(&mut self) -> Result<Option<Value>, Termination> {
        if self.ready.empty() {
            return Ok(None);
        }
        let slot = self.ready.entry(self)?;
        let value = slot.value;
        self.ready = Link(core::mem::take(&mut slot.serial));
        Ok(Some(value))
    }

    pub(super) fn prune_weak(&mut self) -> Result<(), Termination> {
        let hash = self.hash_key;
        for table in 0..self.objects.len() {
            if !self.objects.is_marked(table) {
                continue;
            }
            let Some(Class::Collection(t)) = self.objects.live_at(table).map(|o| &o.class) else {
                continue;
            };
            if !t.kind.weak() {
                continue;
            }
            for i in 0..t.used {
                let entry = self.weak_table(table)?.entry_mut(i).ok_or(Fault::Corrupt)?;
                let key = entry.key;
                entry.serial = 0;
                if key != Value::HOLE
                    && !self.marked_key(key)?
                    && !self.weak_table(table)?.delete(hash, key)?
                {
                    return Err(Fault::Corrupt.into());
                }
            }
            self.weak_table(table)?.finish_pruning(hash)?;
        }
        Ok(())
    }
}
