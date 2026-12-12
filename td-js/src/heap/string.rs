//! Strings and atoms (td-js/DESIGN.md, "Strings"): Latin-1 while every
//! unit fits, else UTF-16, and property keys interned in a weak table
//! keyed per heap.

use super::{Edge, Fault, Heap, Termination};
use crate::scope::siphash_units;
use crate::value::{Ref, StrRef, Value};
use td_alloc::{Budget, BudgetError, BudgetVec};

/// The longest string, in code units (td-js/DESIGN.md, "Strings"). An
/// operation that would make a longer one throws `RangeError`; asked of
/// the heap, it is a fault.
pub const MAX_STRING: usize = 1 << 26;

pub(crate) enum Units {
    Latin1(BudgetVec<u8>),
    Utf16(BudgetVec<u16>),
}

pub(crate) struct Str {
    pub(crate) units: Units,
    /// Whether this string is the atom for its contents.
    pub(crate) atom: bool,
    /// Its keyed hash, once it is an atom.
    pub(crate) hash: u64,
}

/// A string's code units, as it holds them.
#[derive(Clone, Copy, Debug)]
pub enum StrView<'a> {
    Latin1(&'a [u8]),
    Utf16(&'a [u16]),
}

impl<'a> StrView<'a> {
    pub fn len(self) -> usize {
        match self {
            StrView::Latin1(b) => b.len(),
            StrView::Utf16(u) => u.len(),
        }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn units(self) -> impl Iterator<Item = u16> + Clone + 'a {
        let (latin1, utf16): (&[u8], &[u16]) = match self {
            StrView::Latin1(b) => (b, &[]),
            StrView::Utf16(u) => (&[], u),
        };
        latin1
            .iter()
            .map(|&b| u16::from(b))
            .chain(utf16.iter().copied())
    }
    pub fn same(self, other: StrView<'_>) -> bool {
        self.len() == other.len() && self.units().eq(other.units())
    }
}

impl Str {
    pub(crate) fn view(&self) -> StrView<'_> {
        match &self.units {
            Units::Latin1(b) => StrView::Latin1(b),
            Units::Utf16(u) => StrView::Utf16(u),
        }
    }
}

/// Copies `units` into storage, narrowed to Latin-1 when every unit fits.
fn copy_units(
    budget: &Budget,
    len: usize,
    units: impl Iterator<Item = u16> + Clone,
) -> Result<Units, Termination> {
    if Clone::clone(&units).all(|u| u <= 0xFF) {
        let mut out = td_alloc::BudgetVec::with_capacity(budget, len)?;
        for unit in units {
            out.push_within_capacity(unit as u8)
                .map_err(|_| Fault::Corrupt)?;
        }
        Ok(Units::Latin1(out))
    } else {
        let mut out = td_alloc::BudgetVec::with_capacity(budget, len)?;
        for unit in units {
            out.push_within_capacity(unit).map_err(|_| Fault::Corrupt)?;
        }
        Ok(Units::Utf16(out))
    }
}

impl Heap {
    /// A new string holding `view`'s units.
    pub fn alloc_string(&mut self, view: StrView<'_>) -> Result<StrRef, Termination> {
        self.alloc_units(view.len(), view.units())
    }

    /// A new string holding `text`'s UTF-16 units.
    pub fn alloc_str(&mut self, text: &str) -> Result<StrRef, Termination> {
        self.alloc_units(text.encode_utf16().count(), text.encode_utf16())
    }

    fn alloc_units(
        &mut self,
        len: usize,
        units: impl Iterator<Item = u16> + Clone,
    ) -> Result<StrRef, Termination> {
        if len > MAX_STRING {
            return Err(Fault::Bound.into());
        }
        self.safepoint()?;
        // One step, so one refusal is met by at most one collection.
        let units = self.retry(|h| {
            h.strings.make_room()?;
            copy_units(&h.budget, len, Clone::clone(&units))
        })?;
        let s = Str {
            units,
            atom: false,
            hash: 0,
        };
        let r = self.strings.occupy(s).map_err(|_| Fault::Corrupt)?;
        Ok(StrRef(r))
    }

    pub fn string(&self, r: StrRef) -> Result<StrView<'_>, Termination> {
        Ok(self.str_ref(r)?.view())
    }

    pub(crate) fn str_ref(&self, r: StrRef) -> Result<&Str, Termination> {
        self.strings.get(r.0).ok_or(Fault::StaleHandle.into())
    }

    pub fn is_atom(&self, r: StrRef) -> Result<bool, Termination> {
        Ok(self.str_ref(r)?.atom)
    }

    pub(crate) fn atom_hash(&self, units: impl Iterator<Item = u16>) -> u64 {
        siphash_units::<1, 3>(self.hash_key, units)
    }

    /// The atom with `view`'s contents, if there is one.
    pub(crate) fn find_atom(&self, hash: u64, view: StrView<'_>) -> Option<StrRef> {
        self.find_atom_units(hash, view.len(), view.units())
    }

    /// The atom holding the `len` `units`, if there is one: found without
    /// copying them anywhere first.
    fn find_atom_units(
        &self,
        hash: u64,
        len: usize,
        units: impl Iterator<Item = u16> + Clone,
    ) -> Option<StrRef> {
        let mask = self.atoms.len().checked_sub(1)?;
        let mut slot = (hash as usize) & mask;
        for _ in 0..self.atoms.len() {
            let entry = (*self.atoms.get(slot)?)?;
            if let Some(s) = self.strings.get(entry.0) {
                let view = s.view();
                if s.hash == hash && view.len() == len && view.units().eq(Clone::clone(&units)) {
                    return Some(entry);
                }
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    /// Makes room for one more atom, growing the table to keep it at most
    /// half full; refused, it changes nothing.
    fn reserve_atom(&mut self) -> Result<(), Termination> {
        let needed = (self.atom_count as usize)
            .saturating_add(1)
            .saturating_mul(2);
        if needed <= self.atoms.len() {
            return Ok(());
        }
        let size = needed
            .max(16)
            .checked_next_power_of_two()
            .ok_or(BudgetError::Overflow)?;
        let table = BudgetVec::filled(&self.budget, size, None)?;
        let old = core::mem::replace(&mut self.atoms, table);
        for atom in old.iter().flatten() {
            let hash = self.strings.get(atom.0).filter(|s| s.atom).map(|s| s.hash);
            let placed = match hash {
                Some(hash) => self.place_atom(hash, *atom).is_ok(),
                None => false,
            };
            if !placed {
                // The old table is gone: a heap past this is only good
                // to drop.
                self.faulted = true;
                return Err(Fault::Corrupt.into());
            }
        }
        Ok(())
    }

    /// Puts an atom in the first free slot of its probe sequence.
    pub(crate) fn place_atom(&mut self, hash: u64, atom: StrRef) -> Result<(), Termination> {
        let mask = self.atoms.len().checked_sub(1).ok_or(Fault::Corrupt)?;
        let mut slot = (hash as usize) & mask;
        for _ in 0..self.atoms.len() {
            let entry = self.atoms.get_mut(slot).ok_or(Fault::Corrupt)?;
            if entry.is_none() {
                *entry = Some(atom);
                return Ok(());
            }
            slot = (slot + 1) & mask;
        }
        Err(Fault::Corrupt.into())
    }

    /// The atom for `r`'s contents: an existing one, or `r` itself, made
    /// the atom. A safepoint on every path, an atom given or not, so a
    /// stressed heap collects wherever a caller's rooting hole could show.
    pub fn intern(&mut self, r: StrRef) -> Result<StrRef, Termination> {
        self.pinned(&[Edge::Value(Value::from(r))], |h| {
            h.safepoint()?;
            if h.str_ref(r)?.atom {
                return Ok(r);
            }
            let s = h.str_ref(r)?;
            let hash = h.atom_hash(s.view().units());
            if let Some(atom) = h.find_atom(hash, s.view()) {
                return Ok(atom);
            }
            // Grown only for a new atom; a collection frees atoms and
            // never makes one, so the miss stands.
            h.retry(|h| h.reserve_atom())?;
            h.add_atom(hash, r)
        })
    }

    /// Enters `r`, flat and found in no atom, into a table with room. Each
    /// check comes before the first write, so a refusal changes nothing.
    fn add_atom(&mut self, hash: u64, r: StrRef) -> Result<StrRef, Termination> {
        let count = self
            .atom_count
            .checked_add(1)
            .ok_or(Fault::CounterOverflow)?;
        self.strings.get(r.0).ok_or(Fault::Corrupt)?;
        // A table with room has a free slot on every probe sequence, so
        // placing fails only on a corrupt table.
        self.place_atom(hash, r)?;
        self.atom_count = count;
        let s = self.strings.get_mut(r.0).ok_or(Fault::Corrupt)?;
        s.atom = true;
        s.hash = hash;
        Ok(r)
    }

    /// The atom for `text`, made only when there is none yet.
    pub fn intern_str(&mut self, text: &str) -> Result<StrRef, Termination> {
        self.intern_iter(text.encode_utf16().count(), text.encode_utf16())
    }

    /// The atom holding the `len` `units`: found where they lie, a string
    /// made of them only for a new atom. A safepoint on every path.
    fn intern_iter(
        &mut self,
        len: usize,
        units: impl Iterator<Item = u16> + Clone,
    ) -> Result<StrRef, Termination> {
        if len > MAX_STRING {
            return Err(Fault::Bound.into());
        }
        self.safepoint()?;
        let hash = self.atom_hash(Clone::clone(&units));
        if let Some(atom) = self.find_atom_units(hash, len, Clone::clone(&units)) {
            return Ok(atom);
        }
        // One step for the string's slot, its units and the table's room,
        // so one refusal is met by at most one collection and a refusal
        // leaves no string behind; a collection frees atoms and never
        // makes one, so the miss stands.
        let units = self.retry(|h| {
            h.strings.make_room()?;
            h.reserve_atom()?;
            copy_units(&h.budget, len, Clone::clone(&units))
        })?;
        let s = Str {
            units,
            atom: false,
            hash: 0,
        };
        let r = StrRef(self.strings.occupy(s).map_err(|_| Fault::Corrupt)?);
        self.add_atom(hash, r)
    }

    /// Rebuilds the atom table from the live atoms, after a sweep freed
    /// some: the table's size is kept, so nothing is allocated.
    pub(crate) fn rebuild_atoms(&mut self) -> Result<(), Termination> {
        for entry in self.atoms.iter_mut() {
            *entry = None;
        }
        let mut count = 0u32;
        for index in 0..self.strings.len() {
            let Some(slot) = self.strings.slots.get(index as usize) else {
                break;
            };
            let gen = slot.gen;
            let Some(s) = self.strings.live_at(index) else {
                continue;
            };
            if s.atom {
                let hash = s.hash;
                self.place_atom(hash, StrRef(Ref { index, gen }))?;
                count = count.saturating_add(1);
            }
        }
        self.atom_count = count;
        Ok(())
    }
}
