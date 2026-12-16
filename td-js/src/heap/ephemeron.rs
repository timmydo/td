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

    fn clear_key(&self, key: Value) -> Result<Value, Termination> {
        if key.is_undefined() || self.marked_key(key)? {
            Ok(key)
        } else {
            Ok(Value::UNDEFINED)
        }
    }

    fn clear_registry(&mut self, index: u32, len: usize) -> Result<(), Termination> {
        let mut count = 0usize;
        for i in 0..len {
            let Class::Registry { cells, .. } =
                &self.objects.live_at(index).ok_or(Fault::Corrupt)?.class
            else {
                return Err(Fault::Corrupt.into());
            };
            let mut cell = *cells.get(i).ok_or(Fault::Corrupt)?;
            cell.target = self.clear_key(cell.target)?;
            cell.token = self.clear_key(cell.token)?;
            let Class::Registry { cells, .. } =
                &mut self.objects.live_at_mut(index).ok_or(Fault::Corrupt)?.class
            else {
                return Err(Fault::Corrupt.into());
            };
            if cell.target.is_undefined() {
                if i != count {
                    cell = core::mem::replace(cells.get_mut(count).ok_or(Fault::Corrupt)?, cell);
                }
                count += 1;
            }
            *cells.get_mut(i).ok_or(Fault::Corrupt)? = cell;
        }
        let Class::Registry { pending, next, .. } =
            &mut self.objects.live_at_mut(index).ok_or(Fault::Corrupt)?.class
        else {
            return Err(Fault::Corrupt.into());
        };
        *pending = count;
        *next = None;
        if count != 0 {
            *next = self.cleanup.replace(index);
        }
        Ok(())
    }

    pub(crate) fn cleanup_pending(&self) -> bool {
        self.cleanup.is_some()
    }

    /// Consume one cleared cell. Pin both returned values before any safepoint.
    pub(crate) fn take_cleanup(&mut self) -> Result<Option<(Value, Value)>, Termination> {
        while let Some(index) = self.cleanup {
            // Removing a pending cell can move a held value behind
            // a partial mark's cursor.
            let Class::Registry {
                pending,
                next,
                callback,
                cells,
            } = &mut self.objects.write_at(index).ok_or(Fault::Corrupt)?.class
            else {
                return Err(Fault::Corrupt.into());
            };
            if next.is_some_and(|n| n >= index) {
                return Err(Fault::Corrupt.into());
            }
            if *pending == 0 {
                self.cleanup = next.take();
                continue;
            }
            *pending -= 1;
            let tail = cells.pop().ok_or(Fault::Corrupt)?;
            let cell = if *pending == cells.len() {
                tail
            } else {
                core::mem::replace(cells.get_mut(*pending).ok_or(Fault::Corrupt)?, tail)
            };
            if *pending == 0 {
                self.cleanup = next.take();
            }
            super::object::Cell::trim(cells);
            return Ok(Some((*callback, cell.held)));
        }
        Ok(None)
    }

    pub(super) fn prune_weak(&mut self) -> Result<(), Termination> {
        self.cleanup = None;
        let hash = self.hash_key;
        for table in 0..self.objects.len() {
            if !self.objects.is_marked(table) {
                continue;
            }
            let t = match &self.objects.live_at(table).ok_or(Fault::Corrupt)?.class {
                Class::Collection(t) => t,
                Class::WeakRef(key) => {
                    let key = self.clear_key(*key)?;
                    self.objects.live_at_mut(table).ok_or(Fault::Corrupt)?.class =
                        Class::WeakRef(key);
                    continue;
                }
                Class::Registry { cells, .. } => {
                    self.clear_registry(table, cells.len())?;
                    continue;
                }
                _ => continue,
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
