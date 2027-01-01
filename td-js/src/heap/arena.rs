//! One typed arena: slots with generations, a free list, mark bits
//! (td-js/DESIGN.md, "Values and the heap", "Collection").

use crate::value::Ref;
use td_alloc::{Budget, BudgetError, BudgetVec};

/// The free list's end, and an index no slot ever has.
pub(crate) const NONE: u32 = u32::MAX;

pub(crate) enum State<T> {
    Live(T),
    /// On the free list, naming the next free slot.
    Free(u32),
    /// Its generation is spent: never reused.
    Retired,
}

pub(crate) struct Slot<T> {
    pub(crate) gen: u16,
    pub(crate) mark: bool,
    pub(crate) revisit: bool,
    pub(crate) state: State<T>,
}

// A growing vector must admit both layouts. Only the last block and the
// small directory ever need replacing, even when all old slots are live.
const BLOCK: usize = 512;

pub(crate) struct Slots<T> {
    blocks: BudgetVec<BudgetVec<Slot<T>>>,
}

impl<T> Slots<T> {
    pub(crate) fn len(&self) -> usize {
        self.blocks
            .split_last()
            .map_or(0, |(last, full)| full.len() * BLOCK + last.len())
    }

    pub(crate) fn capacity(&self) -> usize {
        self.blocks.split_last().map_or(0, |(last, full)| {
            full.len() * BLOCK + last.capacity().min(BLOCK)
        })
    }

    fn reserve(&mut self) -> Result<(), BudgetError> {
        if let Some(last) = self.blocks.last_mut().filter(|b| b.len() < BLOCK) {
            if last.capacity() <= BLOCK / 2 {
                return BudgetVec::try_reserve(last, 1);
            }
            // A partial block can have a non-power-of-two capacity.
            // Never pay for slots past the end of its index range.
            match BudgetVec::try_reserve_exact(last, BLOCK - last.len()) {
                Err(BudgetError::Limit) => return BudgetVec::try_reserve_exact(last, 1),
                result => return result,
            }
        }
        BudgetVec::try_reserve(&mut self.blocks, 1)?;
        let budget = self.blocks.budget();
        // Grow a small arena on demand. In a large one normally admit a
        // block at once. Near the limit, keep trying a slot at a time.
        let mut next = if self.blocks.is_empty() {
            BudgetVec::new(budget)?
        } else {
            match td_alloc::BudgetVec::with_capacity(budget, BLOCK) {
                Ok(block) => block,
                Err(BudgetError::Limit) => BudgetVec::new(budget)?,
                Err(e) => return Err(e),
            }
        };
        BudgetVec::try_reserve(&mut next, 1)?;
        self.blocks
            .push_within_capacity(next)
            .map_err(|_| BudgetError::Overflow)
    }

    fn push_within_capacity(&mut self, slot: Slot<T>) -> Result<(), Slot<T>> {
        match self.blocks.last_mut() {
            Some(last) if last.len() < BLOCK => last.push_within_capacity(slot),
            _ => Err(slot),
        }
    }

    #[inline]
    pub(crate) fn get(&self, i: usize) -> Option<&Slot<T>> {
        self.blocks.get(i / BLOCK)?.get(i % BLOCK)
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, i: usize) -> Option<&mut Slot<T>> {
        self.blocks.get_mut(i / BLOCK)?.get_mut(i % BLOCK)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Slot<T>> {
        self.blocks.iter().flat_map(|block| block.iter())
    }
}

pub(crate) struct Arena<T> {
    pub(crate) slots: Slots<T>,
    pub(crate) free: u32,
    pub(crate) live: u32,
    pub(crate) free_len: u32,
    pub(crate) retired: u32,
}

impl<T> Arena<T> {
    pub(crate) fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Arena {
            slots: Slots {
                blocks: BudgetVec::new(budget)?,
            },
            free: NONE,
            live: 0,
            free_len: 0,
            retired: 0,
        })
    }

    pub(super) fn live_bytes(&self) -> usize {
        (self.live as usize).saturating_mul(core::mem::size_of::<Slot<T>>())
    }

    /// Makes sure the next `insert` needs no storage: a free slot, or room
    /// for one more. A collection after this only adds free slots.
    pub(crate) fn reserve(&mut self) -> Result<(), BudgetError> {
        if self.free != NONE {
            return Ok(());
        }
        // Even a block with spare room cannot take a slot past the last index.
        if self.slots.len() >= NONE as usize {
            return Err(BudgetError::Overflow);
        }
        if self.slots.len() < self.slots.capacity() {
            return Ok(());
        }
        self.slots.reserve()
    }

    /// Places `value` in a free slot or a new one, or gives it back when
    /// nothing was reserved.
    pub(crate) fn insert(&mut self, value: T) -> Result<Ref, T> {
        let index = self.free;
        if let Some(slot) = self.slots.get_mut(index as usize) {
            let State::Free(next) = slot.state else {
                return Err(value);
            };
            slot.state = State::Live(value);
            self.free = next;
            self.free_len = self.free_len.saturating_sub(1);
            self.live = self.live.saturating_add(1);
            return Ok(Ref {
                index,
                gen: slot.gen,
            });
        }
        let Ok(index) = u32::try_from(self.slots.len()) else {
            return Err(value);
        };
        if index == NONE {
            return Err(value);
        }
        // A placeholder first, so a full vector gives `value` straight back.
        let placeholder = Slot {
            gen: 0,
            mark: false,
            revisit: false,
            state: State::Retired,
        };
        if self.slots.push_within_capacity(placeholder).is_err() {
            return Err(value);
        }
        let Some(slot) = self.slots.get_mut(index as usize) else {
            return Err(value);
        };
        slot.state = State::Live(value);
        self.live = self.live.saturating_add(1);
        Ok(Ref { index, gen: 0 })
    }

    pub(crate) fn get(&self, r: Ref) -> Option<&T> {
        match self.slots.get(r.index as usize) {
            Some(Slot {
                gen,
                state: State::Live(value),
                ..
            }) if *gen == r.gen => Some(value),
            _ => None,
        }
    }

    pub(crate) fn get_mut(&mut self, r: Ref) -> Option<&mut T> {
        let slot = self.slots.get_mut(r.index as usize)?;
        let State::Live(value) = &mut slot.state else {
            return None;
        };
        if slot.gen != r.gen {
            return None;
        }
        // Keep a marked parent gray until the last pause. Coalesce
        // repeated writes without reserving a second work list.
        slot.revisit = slot.mark;
        Some(value)
    }

    /// A mutator following an internal queue link between pauses
    /// needs the same write barrier as an ordinary handle.
    pub(super) fn write_at(&mut self, index: u32) -> Option<&mut T> {
        let gen = self.slots.get(index as usize)?.gen;
        self.get_mut(Ref { index, gen })
    }

    pub(super) fn clear_marks(&mut self) {
        for slot in self.slots.blocks.iter_mut().flat_map(|b| b.iter_mut()) {
            slot.mark = false;
            slot.revisit = false;
        }
    }

    pub(crate) fn revisit(&self, index: u32) -> bool {
        self.slots.get(index as usize).is_some_and(|s| s.revisit)
    }

    /// The live value at an index, whatever its generation: for the
    /// collector, which reaches slots it has itself marked.
    pub(crate) fn live_at(&self, index: u32) -> Option<&T> {
        match self.slots.get(index as usize) {
            Some(Slot {
                state: State::Live(value),
                ..
            }) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn live_at_mut(&mut self, index: u32) -> Option<&mut T> {
        match &mut self.slots.get_mut(index as usize)?.state {
            State::Live(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn is_marked(&self, index: u32) -> bool {
        self.slots.get(index as usize).is_some_and(|s| s.mark)
    }

    /// Marks a live referent: `Ok(true)` the first time, `Err` for a
    /// reference that names no live referent.
    pub(crate) fn mark(&mut self, r: Ref) -> Result<bool, ()> {
        match self.slots.get_mut(r.index as usize) {
            Some(slot) if slot.gen == r.gen && matches!(slot.state, State::Live(_)) => {
                let first = !slot.mark;
                slot.mark = true;
                Ok(first)
            }
            _ => Err(()),
        }
    }

    /// Frees a live slot: its generation advances, so every reference to
    /// what it held fails its check, and a slot whose generation would
    /// wrap is retired instead of reused. Gives back what it held.
    pub(crate) fn release(&mut self, index: u32) -> Option<T> {
        let free = self.free;
        let slot = self.slots.get_mut(index as usize)?;
        if !matches!(slot.state, State::Live(_)) {
            return None;
        }
        slot.mark = false;
        slot.revisit = false;
        let next = match slot.gen.checked_add(1) {
            Some(gen) => {
                slot.gen = gen;
                State::Free(free)
            }
            None => State::Retired,
        };
        let retired = matches!(next, State::Retired);
        let State::Live(value) = core::mem::replace(&mut slot.state, next) else {
            return None;
        };
        self.live = self.live.saturating_sub(1);
        if retired {
            self.retired = self.retired.saturating_add(1);
        } else {
            self.free = index;
            self.free_len = self.free_len.saturating_add(1);
        }
        Some(value)
    }

    /// Frees every live slot left unmarked and clears the survivors'
    /// marks, handing each freed value to `freed` before it is dropped.
    pub(crate) fn sweep(&mut self, mut freed: impl FnMut(&T)) {
        let len = u32::try_from(self.slots.len()).unwrap_or(NONE);
        for index in 0..len {
            let Some(slot) = self.slots.get_mut(index as usize) else {
                break;
            };
            if !matches!(slot.state, State::Live(_)) {
                continue;
            }
            if slot.mark {
                slot.mark = false;
                slot.revisit = false;
                continue;
            }
            if let Some(value) = self.release(index) {
                freed(&value);
            }
        }
    }

    pub(crate) fn len(&self) -> u32 {
        u32::try_from(self.slots.len()).unwrap_or(NONE)
    }
}
