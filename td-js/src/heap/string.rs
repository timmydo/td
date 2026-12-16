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

/// How deep a rope may be; a concatenation that would go deeper flattens
/// a piece first, so marking and flattening walk a stack this deep.
pub const MAX_ROPE_DEPTH: usize = 64;

/// A concatenation shorter than this is copied flat, not made a rope.
pub const ROPE_MIN: usize = 32;

pub(crate) enum Units {
    Latin1(BudgetVec<u8>),
    Utf16(BudgetVec<u16>),
    /// A concatenation not yet flattened.
    Rope(Rope),
}

pub(crate) struct Rope {
    pub(crate) left: StrRef,
    pub(crate) right: StrRef,
    pub(crate) len: u32,
    pub(crate) depth: u8,
    /// Whether every unit fits Latin-1, so its flat form is Latin-1.
    pub(crate) latin1: bool,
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
    /// The string's units, unless it is a rope, which `Heap::flatten`
    /// makes flat first.
    pub(crate) fn view(&self) -> Option<StrView<'_>> {
        match &self.units {
            Units::Latin1(b) => Some(StrView::Latin1(b)),
            Units::Utf16(u) => Some(StrView::Utf16(u)),
            Units::Rope(_) => None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        match &self.units {
            Units::Latin1(b) => b.len(),
            Units::Utf16(u) => u.len(),
            Units::Rope(r) => r.len as usize,
        }
    }

    pub(crate) fn depth(&self) -> u8 {
        match &self.units {
            Units::Rope(r) => r.depth,
            _ => 0,
        }
    }

    pub(crate) fn latin1(&self) -> bool {
        match &self.units {
            Units::Latin1(_) => true,
            Units::Utf16(_) => false,
            Units::Rope(r) => r.latin1,
        }
    }
}

/// Copies `units` into storage, narrowed to Latin-1 when every unit fits.
fn copy_units(
    budget: &Budget,
    len: usize,
    units: impl Iterator<Item = u16> + Clone,
) -> Result<Units, Termination> {
    if units.clone().all(|u| u <= 0xFF) {
        let mut out = BudgetVec::with_capacity(budget, len)?;
        for unit in units {
            out.push_within_capacity(unit as u8)
                .map_err(|_| Fault::Corrupt)?;
        }
        Ok(Units::Latin1(out))
    } else {
        let mut out = BudgetVec::with_capacity(budget, len)?;
        for unit in units {
            out.push_within_capacity(unit).map_err(|_| Fault::Corrupt)?;
        }
        Ok(Units::Utf16(out))
    }
}

impl Heap {
    /// Take an encoded result built in the heap's budget.
    pub(crate) fn alloc_latin1(&mut self, bytes: BudgetVec<u8>) -> Result<StrRef, Termination> {
        if bytes.len() > MAX_STRING {
            return Err(Fault::Bound.into());
        }
        self.safepoint()?;
        self.insert_string(Units::Latin1(bytes))
    }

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
            let copied = copy_units(&h.budget, len, units.clone())?;
            h.strings.reserve()?;
            Ok(copied)
        })?;
        let s = Str {
            units,
            atom: false,
            hash: 0,
        };
        let r = self.strings.insert(s).map_err(|_| Fault::Corrupt)?;
        Ok(StrRef(r))
    }

    /// A flat string's units; a rope is a fault, flattened first.
    pub fn string(&self, r: StrRef) -> Result<StrView<'_>, Termination> {
        self.str_ref(r)?.view().ok_or(Fault::Corrupt.into())
    }

    /// A string's length in code units, a rope's too.
    pub fn string_len(&self, r: StrRef) -> Result<usize, Termination> {
        Ok(self.str_ref(r)?.len())
    }

    /// A nonempty flat run starting at a valid index, without copying the rope.
    pub(crate) fn string_chunk(&self, r: StrRef, i: usize) -> Result<StrView<'_>, Termination> {
        let (r, i) = self.string_leaf(r, i)?;
        match self.string(r)? {
            StrView::Latin1(b) => Ok(StrView::Latin1(b.get(i..).ok_or(Fault::Corrupt)?)),
            StrView::Utf16(u) => Ok(StrView::Utf16(u.get(i..).ok_or(Fault::Corrupt)?)),
        }
    }

    /// The leaf and its local offset. A caller caching the leaf keeps
    /// the source rooted and must not flatten it while reading.
    pub(crate) fn string_leaf(
        &self,
        mut r: StrRef,
        mut i: usize,
    ) -> Result<(StrRef, usize), Termination> {
        for _ in 0..=MAX_ROPE_DEPTH {
            let s = self.str_ref(r)?;
            if i >= s.len() {
                break;
            }
            match &s.units {
                Units::Latin1(_) | Units::Utf16(_) => return Ok((r, i)),
                Units::Rope(rope) => {
                    let left = self.string_len(rope.left)?;
                    if i < left {
                        r = rope.left;
                    } else {
                        i -= left;
                        r = rope.right;
                    }
                }
            }
        }
        Err(Fault::Corrupt.into())
    }

    /// The concatenation of `a` and `b` (§13.15.3 ApplyStringOrNumericBinaryOperator):
    /// a rope unless short; at most `MAX_STRING` units, which the caller
    /// checks first, since past it is the language's `RangeError`.
    pub(crate) fn concat(&mut self, a: StrRef, b: StrRef) -> Result<StrRef, Termination> {
        self.pinned(&[Edge::Value(a.into()), Edge::Value(b.into())], |h| {
            let (la, lb) = (h.str_ref(a)?.len(), h.str_ref(b)?.len());
            if la == 0 {
                return Ok(b);
            }
            if lb == 0 {
                return Ok(a);
            }
            let len = la.checked_add(lb).ok_or(Fault::Bound)?;
            if len > MAX_STRING {
                return Err(Fault::Bound.into());
            }
            h.safepoint()?;
            if len < ROPE_MIN {
                h.flatten(a)?;
                h.flatten(b)?;
                let units = h.retry(|h| {
                    let va = h.string(a)?;
                    let vb = h.string(b)?;
                    copy_units(&h.budget, len, va.units().chain(vb.units()))
                })?;
                return h.insert_string(units);
            }
            // Flatten the deeper piece while the rope would pass its bound.
            for _ in 0..2 {
                let (da, db) = (h.str_ref(a)?.depth(), h.str_ref(b)?.depth());
                if usize::from(da.max(db)) < MAX_ROPE_DEPTH {
                    break;
                }
                h.flatten(if da >= db { a } else { b })?;
            }
            let (sa, sb) = (h.str_ref(a)?, h.str_ref(b)?);
            let depth = sa.depth().max(sb.depth()).saturating_add(1);
            if usize::from(depth) > MAX_ROPE_DEPTH {
                return Err(Fault::Corrupt.into());
            }
            let rope = Rope {
                left: a,
                right: b,
                len: u32::try_from(len).map_err(|_| Fault::Bound)?,
                depth,
                latin1: sa.latin1() && sb.latin1(),
            };
            h.insert_string(Units::Rope(rope))
        })
    }

    fn insert_string(&mut self, units: Units) -> Result<StrRef, Termination> {
        let s = Str {
            units,
            atom: false,
            hash: 0,
        };
        // Room after the units: a refusal here collects with `s` held
        // only by this frame, whose referents (a rope's pieces) the
        // caller pinned.
        self.retry(|h| Ok(h.strings.reserve()?))?;
        let r = self.strings.insert(s).map_err(|_| Fault::Corrupt)?;
        Ok(StrRef(r))
    }

    /// Makes a rope flat in place, its units copied over an explicit
    /// stack as deep as a rope may be; a flat string is left alone.
    pub fn flatten(&mut self, r: StrRef) -> Result<(), Termination> {
        let (len, latin1) = match &self.str_ref(r)?.units {
            Units::Rope(rope) => (rope.len as usize, rope.latin1),
            _ => return Ok(()),
        };
        self.pinned(&[Edge::Value(r.into())], |h| {
            h.safepoint()?;
            let mut units = h.retry(|h| {
                Ok(if latin1 {
                    Units::Latin1(BudgetVec::with_capacity(&h.budget, len)?)
                } else {
                    Units::Utf16(BudgetVec::with_capacity(&h.budget, len)?)
                })
            })?;
            let mut stack = [r; MAX_ROPE_DEPTH + 1];
            let mut depth = 1usize;
            while let Some(top) = depth.checked_sub(1) {
                depth = top;
                let at = *stack.get(top).ok_or(Fault::Corrupt)?;
                let s = h.str_ref(at)?;
                match (&s.units, &mut units) {
                    (Units::Rope(rope), _) => {
                        for piece in [rope.right, rope.left] {
                            *stack.get_mut(depth).ok_or(Fault::Corrupt)? = piece;
                            depth = depth.saturating_add(1);
                        }
                    }
                    (Units::Latin1(from), Units::Latin1(to)) => {
                        for &unit in from.iter() {
                            to.push_within_capacity(unit).map_err(|_| Fault::Corrupt)?;
                        }
                    }
                    (from, Units::Utf16(to)) => {
                        let view = match from {
                            Units::Latin1(b) => StrView::Latin1(b),
                            Units::Utf16(u) => StrView::Utf16(u),
                            Units::Rope(_) => return Err(Fault::Corrupt.into()),
                        };
                        for unit in view.units() {
                            to.push_within_capacity(unit).map_err(|_| Fault::Corrupt)?;
                        }
                    }
                    _ => return Err(Fault::Corrupt.into()),
                }
            }
            let done = match &units {
                Units::Latin1(b) => b.len(),
                Units::Utf16(u) => u.len(),
                Units::Rope(_) => 0,
            };
            if done != len {
                return Err(Fault::Corrupt.into());
            }
            h.strings.get_mut(r.0).ok_or(Fault::StaleHandle)?.units = units;
            Ok(())
        })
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
                let same = |v: StrView<'_>| v.len() == len && v.units().eq(units.clone());
                if s.hash == hash && s.view().is_some_and(same) {
                    return Some(entry);
                }
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    /// Makes room for one more atom, growing the table to keep it at most
    /// half full; refused, it changes nothing.
    fn reserve_atom(&mut self, new_string: bool) -> Result<(), Termination> {
        let needed = (self.atom_count as usize)
            .saturating_add(1)
            .saturating_mul(2);
        if needed <= self.atoms.len() {
            if new_string {
                self.strings.reserve()?;
            }
            return Ok(());
        }
        let size = needed
            .max(16)
            .checked_next_power_of_two()
            .ok_or(BudgetError::Overflow)?;
        let table = BudgetVec::filled(&self.budget, size, None)?;
        // Only the arena grows in place. On refusal drop the prospective
        // table before the sweep so either growth may become unnecessary.
        if new_string {
            self.strings.reserve()?;
        }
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
            h.flatten(r)?;
            let view = h.string(r)?;
            let hash = h.atom_hash(view.units());
            if let Some(atom) = h.find_atom(hash, view) {
                return Ok(atom);
            }
            // Grown only for a new atom; a collection frees atoms and
            // never makes one, so the miss stands.
            h.retry(|h| h.reserve_atom(false))?;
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

    /// The atom with `view`'s contents, found without allocating: none
    /// means no property anywhere has that key.
    pub fn lookup_atom(&self, view: StrView<'_>) -> Option<StrRef> {
        self.find_atom(self.atom_hash(view.units()), view)
    }

    /// The atom for `units`, made only when there is none yet.
    pub fn intern_units(&mut self, units: &[u16]) -> Result<StrRef, Termination> {
        self.intern_iter(units.len(), units.iter().copied())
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
        let hash = self.atom_hash(units.clone());
        if let Some(atom) = self.find_atom_units(hash, len, units.clone()) {
            return Ok(atom);
        }
        // One step for the string's slot, its units and the table's room,
        // so one refusal is met by at most one collection and a refusal
        // leaves no string behind; a collection frees atoms and never
        // makes one, so the miss stands.
        let units = self.retry(|h| {
            // The weak table may need no growth after a retry's sweep.
            // Install its replacement only once the units fit too.
            let copied = copy_units(&h.budget, len, units.clone())?;
            h.reserve_atom(true)?;
            Ok(copied)
        })?;
        let s = Str {
            units,
            atom: false,
            hash: 0,
        };
        let r = StrRef(self.strings.insert(s).map_err(|_| Fault::Corrupt)?);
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
