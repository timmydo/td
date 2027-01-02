//! The heap: typed arenas under the page's script budget, the roots the
//! host and built-ins hold, and the collector (td-js/DESIGN.md, "Values
//! and the heap", "Collection", "Strings", "Memory").
//!
//! Every operation that may allocate is a safepoint: it may collect
//! before its first write, never after. The values an operation is given
//! are pinned for its length, so its own collections keep them; what a
//! caller holds across two operations it roots itself, in the host's
//! root table, a handle scope or the register stack.

pub(crate) mod arena;
pub(crate) mod bigint;
pub(crate) mod binary;
pub(crate) mod collection;
mod ephemeron;
mod gc;
pub(crate) mod iterator;
pub(crate) mod object;
pub(crate) mod promise;
pub(crate) mod string;
mod verify;

use crate::value::{EnvRef, Ref, ShapeRef, StrRef, Value, ValueKind};
use arena::Arena;
use core::sync::atomic::{AtomicU64, Ordering};
use td_alloc::{Budget, BudgetError, BudgetVec};

pub use object::{Attrs, PropertyKey, INLINE_SLOTS, MAX_SHAPE_PROPERTIES, MAX_TRANSITIONS};
pub use string::{StrView, MAX_STRING};
pub use verify::Corrupt;

pub(crate) use object::{Env, Object, Shape, Symbol};
pub(crate) use string::Str;

/// Minimum growth in charged or occupied bytes for automatic marking.
pub const MIN_HEADROOM: usize = 256 << 10;

/// How many references one operation pins at most.
const PINS: usize = 8;

/// An engine fault (td-js/DESIGN.md, "Bounded work", "Engine faults"):
/// an invariant the engine relies on found broken. It ends the page's
/// script uncatchably.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A reference whose referent was freed: its slot's generation moved on.
    StaleHandle,
    /// A handle another heap gave out.
    ForeignHandle,
    /// A string property key that is not an interned atom.
    NotAtom,
    /// A handle scope rooted into while one inside it is open, or used
    /// after it closed.
    ScopeOrder,
    /// An index or length past what its object or a bound admits.
    Bound,
    /// A counter that would overflow.
    CounterOverflow,
    /// Bytecode the validator refused, or a bound it proved found broken.
    Bytecode,
    /// The heap's own invariants found broken.
    Corrupt,
}

/// Why the page's script ends: the uncatchable termination value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Termination {
    /// A refusal after a full collection.
    OutOfMemory,
    Fault(Fault),
    /// The task ran past the deadline its host set.
    Deadline,
    /// The host cancelled the task.
    Cancelled,
}

impl Termination {
    pub fn message(self) -> &'static str {
        match self {
            Termination::OutOfMemory => "out of memory",
            Termination::Fault(_) => "engine fault",
            Termination::Deadline => "script deadline passed",
            Termination::Cancelled => "script stopped",
        }
    }
}

impl From<Fault> for Termination {
    fn from(fault: Fault) -> Self {
        Termination::Fault(fault)
    }
}

/// A budget's refusal is memory the next collection may give back; a size
/// or count that overflowed is not, and is a fault.
impl From<BudgetError> for Termination {
    fn from(error: BudgetError) -> Self {
        match error {
            BudgetError::Overflow => Termination::Fault(Fault::CounterOverflow),
            BudgetError::Limit | BudgetError::Allocation => Termination::OutOfMemory,
        }
    }
}

/// What a heap is made with. There is no default: the hash key must come
/// from the host's random bits (td-js/DESIGN.md, "Determinism"). No
/// `Debug`, so the key is not printed.
#[derive(Clone, Copy)]
pub struct HeapOptions {
    pub hash_key: [u64; 2],
    /// Collect at every safepoint.
    pub stress: bool,
    /// Run the verifier after every collection; a failure is a fault.
    pub verify: bool,
}

impl HeapOptions {
    pub fn new(hash_key: [u64; 2]) -> HeapOptions {
        HeapOptions {
            hash_key,
            stress: false,
            verify: false,
        }
    }
}

/// A heap's identity, carried by every handle it gives out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HeapId(u64);

static NEXT_HEAP: AtomicU64 = AtomicU64::new(1);

fn next_heap_id() -> Result<HeapId, Termination> {
    let mut n = NEXT_HEAP.load(Ordering::Relaxed);
    loop {
        let next = n.checked_add(1).ok_or(Fault::CounterOverflow)?;
        match NEXT_HEAP.compare_exchange_weak(n, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(HeapId(n)),
            Err(current) => n = current,
        }
    }
}

/// A value the host holds in the heap's root table, alive until unrooted.
/// Dropping it without `unroot` keeps its referent until the heap goes.
#[derive(Debug, PartialEq, Eq)]
pub struct Rooted {
    heap: HeapId,
    slot: Ref,
}

/// An open handle scope; closing it releases every local rooted in it.
#[derive(Debug, PartialEq, Eq)]
pub struct Scope {
    heap: HeapId,
    serial: u64,
}

/// A value rooted in a handle scope, valid until that scope closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Local {
    heap: HeapId,
    index: u32,
    serial: u64,
}

/// Live referents per arena.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub objects: u32,
    pub strings: u32,
    pub symbols: u32,
    pub shapes: u32,
    pub envs: u32,
}

/// What the collector has done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub collections: u64,
    /// Collections a refused allocation forced.
    pub refusals: u64,
    /// Rescans of the arenas after the mark stack could not grow.
    pub rescans: u64,
    /// Slots whose generation was spent.
    pub retired: u64,
}

/// A reference of any kind the heap holds: what pins and the mark stack
/// carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Value(Value),
    Shape(ShapeRef),
    Env(EnvRef),
}

pub struct Heap {
    id: HeapId,
    pub(crate) budget: Budget,
    pub(crate) hash_key: [u64; 2],
    pub(crate) stress: bool,
    pub(crate) verify_each: bool,
    pub(crate) objects: Arena<Object>,
    pub(crate) strings: Arena<Str>,
    pub(crate) symbols: Arena<Symbol>,
    pub(crate) shapes: Arena<Shape>,
    pub(crate) envs: Arena<Env>,
    /// The host's root table.
    pub(crate) roots: Arena<Value>,
    /// Handle scopes' locals, each with its scope's serial.
    pub(crate) locals: BudgetVec<(Value, u64)>,
    /// Open scopes: where each one's locals begin, and its serial.
    pub(crate) scopes: BudgetVec<(u32, u64)>,
    next_serial: u64,
    /// The interpreter's registers: traced whole, up to their length.
    pub(crate) registers: BudgetVec<Value>,
    /// The interpreter's frames: each one's code and environment traced.
    pub(crate) frames: BudgetVec<crate::interp::Frame>,
    /// The exception being thrown, between its throw and its handler.
    pub(crate) thrown: Value,
    pub(crate) pins: [Edge; PINS],
    pub(crate) pinned: usize,
    /// Interned atoms, open-addressed by each atom's keyed hash; weak.
    pub(crate) atoms: BudgetVec<Option<StrRef>>,
    pub(crate) atom_count: u32,
    pub(crate) root_shape: ShapeRef,
    overflow_transitions: object::Transitions,
    pub(crate) marking: bool,
    pub(crate) mark_stack: BudgetVec<Edge>,
    /// Variable slots already scanned in the top mark stack entry.
    mark_offset: usize,
    cleanup: Option<u32>,
    ready: ephemeron::Link,
    pub(crate) overflowed: bool,
    /// Set by a collection that faulted part way or failed its
    /// verification: the heap then refuses every allocation.
    pub(crate) faulted: bool,
    #[cfg(test)]
    pub(crate) mark_stack_limit: Option<usize>,
    next_gc_at: usize,
    next_gc_slots: usize,
    pub(crate) stats: Stats,
}

impl Heap {
    /// A heap held to `budget`, the page's script child budget.
    pub fn new(budget: &Budget, options: HeapOptions) -> Result<Heap, Termination> {
        let id = next_heap_id()?;
        let budget = budget.try_clone()?;
        let mut shapes = Arena::new(&budget)?;
        shapes.reserve()?;
        let root_shape = shapes
            .insert(Shape::root())
            .map(ShapeRef)
            .map_err(|_| Termination::OutOfMemory)?;
        let mut heap = Heap {
            id,
            hash_key: options.hash_key,
            stress: options.stress,
            verify_each: options.verify,
            objects: Arena::new(&budget)?,
            strings: Arena::new(&budget)?,
            symbols: Arena::new(&budget)?,
            shapes,
            envs: Arena::new(&budget)?,
            roots: Arena::new(&budget)?,
            locals: BudgetVec::new(&budget)?,
            scopes: BudgetVec::new(&budget)?,
            next_serial: 1,
            registers: BudgetVec::new(&budget)?,
            frames: BudgetVec::new(&budget)?,
            thrown: Value::UNDEFINED,
            pins: [Edge::Value(Value::UNDEFINED); PINS],
            pinned: 0,
            atoms: BudgetVec::new(&budget)?,
            atom_count: 0,
            root_shape,
            overflow_transitions: object::Transitions::Unused,
            marking: false,
            mark_stack: BudgetVec::new(&budget)?,
            mark_offset: 0,
            cleanup: None,
            ready: Default::default(),
            overflowed: false,
            faulted: false,
            #[cfg(test)]
            mark_stack_limit: None,
            next_gc_at: 0,
            next_gc_slots: usize::MAX,
            stats: Stats::default(),
            budget,
        };
        heap.reserve_gray()?;
        heap.next_gc_at = heap.budget.used().saturating_add(MIN_HEADROOM);
        Ok(heap)
    }

    pub fn id(&self) -> HeapId {
        self.id
    }

    pub fn stats(&self) -> Stats {
        let retired = [
            self.objects.retired,
            self.strings.retired,
            self.symbols.retired,
            self.shapes.retired,
            self.envs.retired,
            self.roots.retired,
        ];
        Stats {
            retired: retired.iter().map(|&n| u64::from(n)).sum(),
            ..self.stats
        }
    }

    pub fn counts(&self) -> Counts {
        Counts {
            objects: self.objects.live,
            strings: self.strings.live,
            symbols: self.symbols.live,
            shapes: self.shapes.live,
            envs: self.envs.live,
        }
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    // A free slot remains charged, including on reuse. Count occupied
    // slots separately to pace churn in arenas that have stopped growing.
    fn occupied(&self) -> usize {
        self.objects
            .live_bytes()
            .saturating_add(self.strings.live_bytes())
            .saturating_add(self.symbols.live_bytes())
            .saturating_add(self.shapes.live_bytes())
            .saturating_add(self.envs.live_bytes())
    }

    #[cfg(test)]
    pub(crate) fn set_gc_threshold(&mut self, bytes: usize) {
        self.next_gc_at = bytes;
        self.next_gc_slots = bytes;
    }

    /// Collect on stress, a mark in progress or either growth threshold.
    pub(crate) fn safepoint(&mut self) -> Result<(), Termination> {
        if self.faulted {
            return Err(Fault::Corrupt.into());
        }
        if self.marking
            || self.stress
            || self.budget.used() >= self.next_gc_at
            || self.occupied() >= self.next_gc_slots
        {
            self.collect_step(self.stress)?;
        }
        Ok(())
    }

    /// A full collection, at a safepoint the caller chose.
    pub fn collect(&mut self) -> Result<(), Termination> {
        self.collect_step(true)
    }

    fn collect_step(&mut self, whole: bool) -> Result<(), Termination> {
        if self.faulted {
            return Err(Fault::Corrupt.into());
        }
        if let Err(e) = self.collect_inner(whole) {
            // Marks may be left set: the heap is only good to drop.
            self.faulted = true;
            return Err(e);
        }
        if self.marking {
            return Ok(());
        }
        let used = self.budget.used();
        self.next_gc_at = used
            .saturating_mul(2)
            .max(used.saturating_add(MIN_HEADROOM));
        let live = self.occupied();
        // After a large burst we still sweep all arenas and can have
        // wide payloads. Keep headroom proportional to that cost too.
        let room = live.max(used / 4);
        let limit = self.budget.limit();
        let room = if used >= limit - limit / 4 {
            room / 4
        } else if used >= limit / 2 {
            room / 2
        } else {
            room
        };
        self.next_gc_slots = live.saturating_add(room.max(MIN_HEADROOM));
        if self.verify_each && self.verify().is_err() {
            self.faulted = true;
            return Err(Fault::Corrupt.into());
        }
        Ok(())
    }

    /// Makes sure the mark stack can hold every live object, shape and
    /// environment, and one more. A partially traced referent goes
    /// back only after being popped, so each live slot needs room for
    /// at most one entry. Freeing a slot frees its room too.
    pub(crate) fn reserve_gray(&mut self) -> Result<(), Termination> {
        let need = self.gray_room().saturating_add(1);
        let have = self.mark_stack.capacity();
        if need > have {
            let more = need.saturating_sub(self.mark_stack.len());
            self.mark_stack.try_reserve(more)?;
        }
        Ok(())
    }

    /// The live objects, shapes and environments: what marking may push.
    pub(crate) fn gray_room(&self) -> usize {
        let live = [self.objects.live, self.shapes.live, self.envs.live];
        live.iter()
            .fold(0usize, |n, &s| n.saturating_add(s as usize))
    }

    /// Runs a step that only reserves or builds storage: on refusal it
    /// collects and runs the step again, and a second refusal is out of
    /// memory. A step must change nothing visible before it succeeds.
    pub(crate) fn retry<R>(
        &mut self,
        mut step: impl FnMut(&mut Self) -> Result<R, Termination>,
    ) -> Result<R, Termination> {
        match step(self) {
            Err(Termination::OutOfMemory) => {}
            done => return done,
        }
        self.stats.refusals = self.stats.refusals.saturating_add(1);
        self.collect()?;
        step(self)
    }

    /// Runs an operation with `edges` pinned, so the collections inside
    /// it keep them; each is checked first.
    pub(crate) fn pinned<R>(
        &mut self,
        edges: &[Edge],
        op: impl FnOnce(&mut Self) -> Result<R, Termination>,
    ) -> Result<R, Termination> {
        for &edge in edges {
            self.check_edge(edge)?;
        }
        let base = self.pinned;
        let room = self.pins.get_mut(base..).ok_or(Fault::Corrupt)?;
        if edges.len() > room.len() {
            return Err(Fault::Corrupt.into());
        }
        for (slot, &edge) in room.iter_mut().zip(edges) {
            *slot = edge;
        }
        self.pinned = base.saturating_add(edges.len());
        let result = op(self);
        for slot in self.pins.iter_mut().skip(base) {
            *slot = Edge::Value(Value::UNDEFINED);
        }
        self.pinned = base;
        result
    }

    /// Whether a value names a live referent of its kind.
    pub fn check(&self, value: Value) -> Result<(), Termination> {
        let live = match value.kind() {
            ValueKind::BigInt => self.big(value).is_ok(),
            ValueKind::String => value
                .string()
                .is_some_and(|r| self.strings.get(r.0).is_some()),
            ValueKind::Symbol => value
                .symbol()
                .is_some_and(|r| self.symbols.get(r.0).is_some()),
            ValueKind::Object => value
                .object()
                .is_some_and(|r| self.objects.get(r.0).is_some()),
            _ => true,
        };
        if live {
            Ok(())
        } else {
            Err(Fault::StaleHandle.into())
        }
    }

    pub(crate) fn check_edge(&self, edge: Edge) -> Result<(), Termination> {
        let live = match edge {
            Edge::Value(value) => return self.check(value),
            Edge::Shape(r) => self.shapes.get(r.0).is_some(),
            Edge::Env(r) => self.envs.get(r.0).is_some(),
        };
        if live {
            Ok(())
        } else {
            Err(Fault::StaleHandle.into())
        }
    }

    fn own(&self, heap: HeapId) -> Result<(), Termination> {
        if heap == self.id {
            Ok(())
        } else {
            Err(Fault::ForeignHandle.into())
        }
    }

    // The host's root table.

    /// Roots `value` until `unroot`.
    pub fn root(&mut self, value: Value) -> Result<Rooted, Termination> {
        self.pinned(&[Edge::Value(value)], |h| {
            h.safepoint()?;
            h.retry(|h| Ok(h.roots.reserve()?))?;
            let slot = h.roots.insert(value).map_err(|_| Fault::Corrupt)?;
            Ok(Rooted { heap: h.id, slot })
        })
    }

    pub fn rooted(&self, root: &Rooted) -> Result<Value, Termination> {
        self.own(root.heap)?;
        self.roots
            .get(root.slot)
            .copied()
            .ok_or(Fault::StaleHandle.into())
    }

    pub fn set_rooted(&mut self, root: &Rooted, value: Value) -> Result<(), Termination> {
        self.own(root.heap)?;
        self.check(value)?;
        let slot = self.roots.get_mut(root.slot).ok_or(Fault::StaleHandle)?;
        *slot = value;
        Ok(())
    }

    pub fn unroot(&mut self, root: Rooted) -> Result<(), Termination> {
        self.own(root.heap)?;
        if self.roots.get(root.slot).is_none() {
            return Err(Fault::StaleHandle.into());
        }
        self.roots.release(root.slot.index);
        Ok(())
    }

    // Handle scopes, for Rust code holding values across allocation.

    pub fn open_scope(&mut self) -> Result<Scope, Termination> {
        let serial = self.next_serial;
        let next = serial.checked_add(1).ok_or(Fault::CounterOverflow)?;
        let base = u32::try_from(self.locals.len()).map_err(|_| Fault::CounterOverflow)?;
        self.safepoint()?;
        self.retry(|h| Ok(h.scopes.try_reserve(1)?))?;
        self.next_serial = next;
        self.scopes
            .push_within_capacity((base, serial))
            .map_err(|_| Fault::Corrupt)?;
        Ok(Scope {
            heap: self.id,
            serial,
        })
    }

    /// Where an open `scope` sits among the open scopes.
    fn scope_at(&self, scope: &Scope) -> Result<usize, Termination> {
        self.own(scope.heap)?;
        self.scopes
            .iter()
            .position(|&(_, s)| s == scope.serial)
            .ok_or(Fault::ScopeOrder.into())
    }

    /// Refuses a `scope` that is not the innermost open one: rooting into
    /// an outer scope while an inner one is open is a built-in's mistake,
    /// refused loudly rather than closing the inner scope under its user.
    fn innermost(&self, scope: &Scope) -> Result<(), Termination> {
        let at = self.scope_at(scope)?;
        if at.saturating_add(1) == self.scopes.len() {
            Ok(())
        } else {
            Err(Fault::ScopeOrder.into())
        }
    }

    /// Roots `value` in `scope`, which must be the innermost open one.
    pub fn local(&mut self, scope: &Scope, value: Value) -> Result<Local, Termination> {
        self.innermost(scope)?;
        let index = u32::try_from(self.locals.len()).map_err(|_| Fault::CounterOverflow)?;
        self.pinned(&[Edge::Value(value)], |h| {
            h.safepoint()?;
            h.retry(|h| Ok(h.locals.try_reserve(1)?))
        })?;
        self.locals
            .push_within_capacity((value, scope.serial))
            .map_err(|_| Fault::Corrupt)?;
        Ok(Local {
            heap: self.id,
            index,
            serial: scope.serial,
        })
    }

    pub fn get_local(&self, local: Local) -> Result<Value, Termination> {
        self.own(local.heap)?;
        match self.locals.get(local.index as usize) {
            Some(&(value, serial)) if serial == local.serial => Ok(value),
            _ => Err(Fault::StaleHandle.into()),
        }
    }

    pub fn set_local(&mut self, local: Local, value: Value) -> Result<(), Termination> {
        self.own(local.heap)?;
        self.check(value)?;
        match self.locals.get_mut(local.index as usize) {
            Some(entry) if entry.1 == local.serial => {
                entry.0 = value;
                Ok(())
            }
            _ => Err(Fault::StaleHandle.into()),
        }
    }

    /// Closes `scope` and every scope opened inside it that is still open
    /// (one a built-in left on an error path), releasing their locals; a
    /// scope closed already is refused.
    pub fn close_scope(&mut self, scope: &Scope) -> Result<(), Termination> {
        let at = self.scope_at(scope)?;
        if let Some(&(base, _)) = self.scopes.get(at) {
            self.locals.truncate(base as usize);
        }
        self.scopes.truncate(at);
        Ok(())
    }

    // The interpreter's register stack, a root the collector traces whole.

    pub fn push_register(&mut self, value: Value) -> Result<u32, Termination> {
        let index = u32::try_from(self.registers.len()).map_err(|_| Fault::CounterOverflow)?;
        self.pinned(&[Edge::Value(value)], |h| {
            h.safepoint()?;
            h.retry(|h| Ok(h.registers.try_reserve(1)?))
        })?;
        self.registers
            .push_within_capacity(value)
            .map_err(|_| Fault::Corrupt)?;
        Ok(index)
    }

    pub fn register(&self, index: u32) -> Result<Value, Termination> {
        self.registers
            .get(index as usize)
            .copied()
            .ok_or(Fault::Bound.into())
    }

    pub fn set_register(&mut self, index: u32, value: Value) -> Result<(), Termination> {
        self.check(value)?;
        let slot = self.registers.get_mut(index as usize).ok_or(Fault::Bound)?;
        *slot = value;
        Ok(())
    }

    pub fn registers_len(&self) -> u32 {
        u32::try_from(self.registers.len()).unwrap_or(u32::MAX)
    }

    pub fn truncate_registers(&mut self, len: u32) {
        self.registers.truncate(len as usize);
    }
}
