//! The collector (td-js/DESIGN.md, "Collection"): precise, non-moving,
//! incremental mark and synchronous sweep. Marking runs over an explicit stack,
//! never Rust recursion; a stack that cannot grow leaves what it could not
//! hold marked but untraced, and the arenas are rescanned for marked
//! referents until a pass pushes nothing it could not hold.

use super::object::{Class, Props, MAX_TRANSITIONS};
use super::string::{Units, MAX_ROPE_DEPTH};
use super::{Edge, Fault, Heap, Termination};
use crate::value::{EnvRef, Ref, ShapeRef, StrRef, Value, ValueKind};

// Variable-length payloads in one referent share a cursor. Only the
// top stack entry can be partial. Its first unscanned slot is an
// offset across class data, code children, then object properties.
const MARK_SLOTS: usize = 1024;

struct Scan {
    skip: usize,
    left: usize,
    partial: bool,
}

impl Scan {
    fn full() -> Self {
        Self {
            skip: 0,
            left: usize::MAX,
            partial: false,
        }
    }

    fn range(&mut self, len: usize) -> core::ops::Range<usize> {
        let start = self.skip.min(len);
        self.skip -= start;
        let count = self.left.min(len - start);
        self.left -= count;
        self.partial |= start + count < len;
        start..start + count
    }
}

impl Heap {
    pub(crate) fn collect_inner(&mut self, whole: bool) -> Result<(), Termination> {
        if whole && self.marking {
            // Allocation retry must reclaim even objects that died
            // after this cycle began. Weak lists have not been linked.
            self.objects.clear_marks();
            self.envs.clear_marks();
            self.shapes.clear_marks();
            self.symbols.clear_marks();
            self.strings.clear_marks();
            self.marking = false;
        }
        if !self.marking {
            self.mark_stack.clear();
            self.mark_offset = 0;
            self.overflowed = false;
            self.mark_roots()?;
        }
        if !whole {
            self.marking = true;
            self.mark_step()?;
            if !self.mark_stack.is_empty() && !self.overflowed {
                return Ok(());
            }
            self.marking = false;
            self.mark_roots()?;
            for i in 0..self.objects.len() {
                if self.objects.revisit(i) {
                    self.trace_object(i, &mut Scan::full())?;
                } else if self.objects.is_marked(i)
                    && matches!(self.objects.live_at(i).map(|o| &o.class), Some(Class::Collection(t)) if t.kind == super::collection::Kind::WeakMap)
                {
                    self.trace_weak(i)?;
                }
            }
            for i in 0..self.envs.len() {
                if self.envs.revisit(i) {
                    self.trace_env(i, &mut Scan::full())?;
                }
            }
        }
        self.stats.collections = self.stats.collections.saturating_add(1);
        self.drain()?;
        while self.overflowed {
            self.overflowed = false;
            self.stats.rescans = self.stats.rescans.saturating_add(1);
            self.rescan()?;
            self.drain()?;
        }
        self.prune_weak()?;
        self.prune_transitions()?;
        self.objects.sweep(|_| {});
        self.envs.sweep(|_| {});
        self.symbols.sweep(|_| {});
        self.shapes.sweep(|_| {});
        let mut atoms_freed = false;
        self.strings.sweep(|s| atoms_freed |= s.atom);
        if atoms_freed {
            self.rebuild_atoms()?;
        }
        Ok(())
    }

    fn mark_step(&mut self) -> Result<(), Termination> {
        let mut left = MARK_SLOTS;
        for _ in 0..64 {
            if left == 0 || self.overflowed {
                break;
            }
            let Some(edge) = self.mark_stack.pop() else {
                break;
            };
            let skip = core::mem::take(&mut self.mark_offset);
            if skip != 0 {
                // Entries may have moved or disappeared. A changed
                // parent will be traced from scratch at the final pause.
                let changed = match edge {
                    Edge::Env(e) => self.envs.revisit(e.0.index),
                    Edge::Value(v) => self
                        .objects
                        .revisit(v.object().ok_or(Fault::Corrupt)?.0.index),
                    Edge::Shape(_) => return Err(Fault::Corrupt.into()),
                };
                if changed {
                    continue;
                }
            }
            let mut scan = Scan {
                skip,
                left,
                partial: false,
            };
            self.trace(edge, &mut scan)?;
            // A partial offset must leave at least one slot to visit.
            if scan.skip != 0 || (skip != 0 && scan.left == left) {
                return Err(Fault::Corrupt.into());
            }
            if scan.partial {
                // The popped parent still owns its reserved stack slot.
                // On overflow the fallback rescans the whole referent.
                self.gray(edge);
                if !self.overflowed {
                    self.mark_offset = skip.checked_add(left).ok_or(Fault::Corrupt)?;
                }
                break;
            }
            left = scan.left;
        }
        Ok(())
    }

    fn mark_roots(&mut self) -> Result<(), Termination> {
        self.mark_edge(Edge::Shape(self.root_shape))?;
        for i in 0..self.pinned {
            let edge = *self.pins.get(i).ok_or(Fault::Corrupt)?;
            self.mark_edge(edge)?;
        }
        for index in 0..self.roots.len() {
            if let Some(&value) = self.roots.live_at(index) {
                self.mark_value(value)?;
            }
        }
        for i in 0..self.locals.len() {
            let (value, _) = *self.locals.get(i).ok_or(Fault::Corrupt)?;
            self.mark_value(value)?;
        }
        for i in 0..self.registers.len() {
            let value = *self.registers.get(i).ok_or(Fault::Corrupt)?;
            self.mark_value(value)?;
        }
        for i in 0..self.frames.len() {
            let frame = self.frames.get(i).ok_or(Fault::Corrupt)?;
            let (code, env, eval) = (frame.code_obj, frame.env, frame.eval);
            if let Some(owner) = frame.continuation {
                self.mark_value(owner.into())?;
            }
            if let Some(e) = eval {
                self.mark_env(e)?;
            }
            self.mark_value(code.into())?;
            if let Some(e) = env {
                self.mark_env(e)?;
            }
        }
        self.mark_value(self.thrown)?;
        Ok(())
    }

    /// Queues a newly marked or partially traced referent. If the
    /// stack cannot hold it, the rescan will find it marked.
    fn gray(&mut self, edge: Edge) {
        #[cfg(test)]
        if self
            .mark_stack_limit
            .is_some_and(|limit| self.mark_stack.len() >= limit)
        {
            self.overflowed = true;
            return;
        }
        if self.mark_stack.len() == self.mark_stack.capacity()
            && self.mark_stack.try_reserve(1).is_err()
        {
            self.overflowed = true;
            return;
        }
        if self.mark_stack.push_within_capacity(edge).is_err() {
            self.overflowed = true;
        }
    }

    pub(crate) fn mark_edge(&mut self, edge: Edge) -> Result<(), Termination> {
        match edge {
            Edge::Value(value) => self.mark_value(value),
            Edge::Shape(r) => self.mark_shape(r),
            Edge::Env(r) => self.mark_env(r),
        }
    }

    pub(crate) fn mark_value(&mut self, value: Value) -> Result<(), Termination> {
        match value.kind() {
            ValueKind::String | ValueKind::BigInt => {
                let r = value
                    .string()
                    .or_else(|| value.bigint())
                    .ok_or(Fault::Corrupt)?;
                if self.strings.mark(r.0).map_err(|_| Fault::Corrupt)? {
                    self.mark_rope(r)?;
                }
            }
            ValueKind::Symbol => {
                let r = value.symbol().ok_or(Fault::Corrupt)?;
                if self.symbols.mark(r.0).map_err(|_| Fault::Corrupt)? {
                    // A symbol's one edge is to a string, a rope's pieces
                    // marked with it.
                    let symbol = self.symbols.live_at_mut(r.0.index).ok_or(Fault::Corrupt)?;
                    let description = symbol.description;
                    let waiting = core::mem::take(&mut symbol.waiting);
                    self.wake(waiting)?;
                    if let Some(d) = description {
                        if self.strings.mark(d.0).map_err(|_| Fault::Corrupt)? {
                            self.mark_rope(d)?;
                        }
                    }
                }
            }
            ValueKind::Object => {
                let r = value.object().ok_or(Fault::Corrupt)?;
                if self.objects.mark(r.0).map_err(|_| Fault::Corrupt)? {
                    let object = self.objects.live_at_mut(r.0.index).ok_or(Fault::Corrupt)?;
                    let waiting = core::mem::take(&mut object.waiting);
                    self.wake(waiting)?;
                    self.gray(Edge::Value(value));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Marks a rope's pieces, newly marked: depth first over a stack as
    /// deep as a rope may be, never recursing.
    fn mark_rope(&mut self, r: StrRef) -> Result<(), Termination> {
        let mut stack = [r; MAX_ROPE_DEPTH + 1];
        let mut len = 1usize;
        while let Some(top) = len.checked_sub(1) {
            len = top;
            let at = *stack.get(top).ok_or(Fault::Corrupt)?;
            let Some(Units::Rope(rope)) = self.strings.get(at.0).map(|s| &s.units) else {
                continue;
            };
            let (left, right) = (rope.left, rope.right);
            for piece in [right, left] {
                if self.strings.mark(piece.0).map_err(|_| Fault::Corrupt)? {
                    *stack.get_mut(len).ok_or(Fault::Corrupt)? = piece;
                    len = len.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    fn mark_shape(&mut self, r: ShapeRef) -> Result<(), Termination> {
        if self.shapes.mark(r.0).map_err(|_| Fault::Corrupt)? {
            self.gray(Edge::Shape(r));
        }
        Ok(())
    }

    fn mark_env(&mut self, r: EnvRef) -> Result<(), Termination> {
        if self.envs.mark(r.0).map_err(|_| Fault::Corrupt)? {
            self.gray(Edge::Env(r));
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<(), Termination> {
        loop {
            if let Some(value) = self.ready_value()? {
                self.mark_value(value)?;
            } else if let Some(edge) = self.mark_stack.pop() {
                self.trace(edge, &mut Scan::full())?;
            } else {
                return Ok(());
            }
        }
    }

    /// Marks what a marked referent refers to.
    fn trace(&mut self, edge: Edge, scan: &mut Scan) -> Result<(), Termination> {
        match edge {
            Edge::Value(value) => {
                let r = value.object().ok_or(Fault::Corrupt)?;
                self.trace_object(r.0.index, scan)
            }
            Edge::Shape(r) => self.trace_shape(r.0.index),
            Edge::Env(r) => self.trace_env(r.0.index, scan),
        }
    }

    fn trace_object(&mut self, index: u32, scan: &mut Scan) -> Result<(), Termination> {
        let object = self.objects.live_at(index).ok_or(Fault::Corrupt)?;
        let len = object.len;
        let proto = object.proto;
        let private = object.private;
        let shape = match &object.props {
            Props::Shaped(s, _) => Some(*s),
            Props::Dict(_) => None,
        };
        if let Some(s) = shape {
            self.mark_shape(s)?;
        }
        if let Some(p) = proto {
            self.mark_value(p.into())?;
        }
        if let Some(p) = private {
            self.mark_value(p.into())?;
        }
        self.trace_class(index, scan)?;
        for slot in scan.range(len as usize) {
            let slot = slot as u32;
            let object = self.objects.live_at(index).ok_or(Fault::Corrupt)?;
            let value = object.slot(slot).ok_or(Fault::Corrupt)?;
            let key = match &object.props {
                Props::Dict(dict) => dict.entries.get(slot as usize).and_then(|e| e.key),
                Props::Shaped(..) => None,
            };
            self.mark_value(value)?;
            if let Some(key) = key {
                self.mark_value(key.value())?;
            }
        }
        Ok(())
    }

    /// Marks what an object's class holds: a closure's environment and
    /// code, a code's constants, inner functions and name, an array's
    /// elements, an accessor's pair, an enumeration's object and keys.
    fn trace_class(&mut self, index: u32, scan: &mut Scan) -> Result<(), Termination> {
        let class = &self.objects.live_at(index).ok_or(Fault::Corrupt)?.class;
        let (pair, len) = match class {
            Class::ModuleRecord | Class::ModuleNamespace => return Ok(()),
            Class::ModuleWait {
                owner,
                promise,
                prior,
                ..
            } => ([(*owner).into(), (*promise).into()], prior.len()),
            Class::ModuleBinding { names, key } => ([(*names).into(), (*key).into()], 0),
            Class::TypedArray(a) => ([a.view.buffer.into(), Value::UNDEFINED], 0),
            Class::DataView(v) => ([v.buffer.into(), Value::UNDEFINED], 0),
            Class::ArrayBuffer(_)
            | Class::Ordinary
            | Class::Native(_)
            | Class::RegExp(_)
            | Class::Date(_)
            | Class::Error => return Ok(()),
            Class::RegExpIterator {
                matcher, subject, ..
            } => ([*matcher, *subject], 0),
            Class::Proxy {
                target, handler, ..
            } => (
                [
                    target.map_or(Value::UNDEFINED, Value::from),
                    handler.map_or(Value::UNDEFINED, Value::from),
                ],
                0,
            ),
            Class::Revoker(o) => (
                [o.map_or(Value::UNDEFINED, Value::from), Value::UNDEFINED],
                0,
            ),
            Class::Promise(r) => {
                for v in r.edges() {
                    self.mark_value(v)?;
                }
                return Ok(());
            }
            Class::AsyncRequest(r) => {
                let (promise, value, next) = (r.promise, r.value, r.next);
                if let Some(next) = next {
                    self.mark_value(next.into())?;
                }
                ([promise.into(), value], 0)
            }
            Class::Continuation(state, requests) => {
                let saved = match state {
                    crate::interp::Continuation::Suspended(f) => {
                        Some((f.code_obj, f.env, f.eval, f.registers.len()))
                    }
                    _ => None,
                };
                match *requests {
                    super::object::Requests::Pending { first, last } => {
                        self.mark_value(first.into())?;
                        self.mark_value(last.into())?;
                    }
                    super::object::Requests::Function(p) => self.mark_value(p.into())?,
                    _ => {}
                }
                let Some((code, env, eval, len)) = saved else {
                    return Ok(());
                };
                for e in [env, eval].into_iter().flatten() {
                    self.mark_env(e)?;
                }
                ([code.into(), Value::UNDEFINED], len)
            }
            Class::Arguments { env, .. } => {
                if let Some(e) = *env {
                    self.mark_env(e)?;
                }
                return Ok(());
            }
            Class::AsyncArray(state) => {
                for value in state.edges() {
                    self.mark_value(value)?;
                }
                return Ok(());
            }
            Class::IteratorHelper(helper) => {
                if let Some(helper) = *helper {
                    for value in helper.edges() {
                        self.mark_value(value)?;
                    }
                }
                return Ok(());
            }
            Class::IteratorWrapper(super::iterator::Record { iterator, next })
            | Class::AsyncFromSync { iterator, next } => ([(*iterator).into(), *next], 0),
            Class::Primitive(v) | Class::Iterator { target: v, .. } => ([*v, Value::UNDEFINED], 0),
            Class::WeakRef(_) => return Ok(()),
            Class::Registry {
                callback, cells, ..
            } => ([*callback, Value::UNDEFINED], cells.len()),
            Class::CollectionIterator { target, .. } => ([*target, Value::UNDEFINED], 0),
            Class::Collection(table) if table.kind.weak() => {
                // Mutating a table can move its entries. Do not link
                // ephemerons until script can no longer run.
                return if self.marking {
                    Ok(())
                } else {
                    self.trace_weak(index)
                };
            }
            Class::Collection(table) => ([Value::UNDEFINED; 2], table.edges()),
            Class::Bound { target, this, args } => ([*target, *this], args.len()),
            Class::Closure {
                env,
                code,
                home,
                fields,
                key,
                ..
            } => {
                let (env, code, home, fields, key) = (*env, *code, *home, *fields, *key);
                self.mark_value(key)?;
                for obj in [home, fields].into_iter().flatten() {
                    self.mark_value(obj.into())?;
                }
                if let Some(e) = env {
                    self.mark_env(e)?;
                }
                if let Some(c) = code {
                    self.mark_value(c.into())?;
                }
                return Ok(());
            }
            Class::Accessor { get, set } => ([*get, *set], 0),
            Class::ForIn {
                target,
                enumeration,
                ..
            } => ([*target, Value::UNDEFINED], enumeration.keys.len()),
            Class::Array { elements, .. } => ([Value::UNDEFINED; 2], elements.len()),
            Class::Code(code) => ([code.name, Value::UNDEFINED], code.consts.len()),
        };
        for value in pair {
            self.mark_value(value)?;
        }
        for i in scan.range(len) {
            let value = match &self.objects.live_at(index).ok_or(Fault::Corrupt)?.class {
                Class::Continuation(crate::interp::Continuation::Suspended(f), _) => {
                    f.registers.get(i).copied()
                }
                Class::ForIn { enumeration, .. } => enumeration.keys.get(i).copied(),
                Class::Array { elements, .. } => elements.get(i).copied(),
                Class::Code(code) => code.consts.get(i).copied(),
                Class::Registry { cells, .. } => cells.get(i).map(|c| c.held),
                Class::Collection(table) => table.edge(i),
                Class::ModuleWait { prior, .. } => prior.get(i).copied().map(Value::from),
                Class::Bound { args, .. } => args.get(i).copied(),
                _ => None,
            };
            self.mark_value(value.ok_or(Fault::Corrupt)?)?;
        }
        let children = match &self.objects.live_at(index).ok_or(Fault::Corrupt)?.class {
            Class::Code(code) => code.children.len(),
            _ => 0,
        };
        for i in scan.range(children) {
            let child = match &self.objects.live_at(index).ok_or(Fault::Corrupt)?.class {
                Class::Code(code) => code.children.get(i).copied(),
                _ => None,
            };
            self.mark_value(child.ok_or(Fault::Corrupt)?.into())?;
        }
        Ok(())
    }

    fn trace_shape(&mut self, index: u32) -> Result<(), Termination> {
        let shape = self.shapes.live_at(index).ok_or(Fault::Corrupt)?;
        let parent = shape.parent;
        let key = shape.key;
        if let Some(p) = parent {
            self.mark_shape(p)?;
        }
        if let Some(k) = key {
            self.mark_value(k.value())?;
        }
        Ok(())
    }

    fn trace_env(&mut self, index: u32, scan: &mut Scan) -> Result<(), Termination> {
        let env = self.envs.live_at(index).ok_or(Fault::Corrupt)?;
        let parent = env.parent;
        let len = env.slots.len();
        for obj in [env.names, env.method, env.with_object]
            .into_iter()
            .flatten()
        {
            self.mark_value(obj.into())?
        }
        if let Some(p) = parent {
            self.mark_env(p)?;
        }
        for slot in scan.range(len) {
            let value = self
                .envs
                .live_at(index)
                .and_then(|e| e.slots.get(slot).copied())
                .ok_or(Fault::Corrupt)?;
            self.mark_value(value)?;
        }
        Ok(())
    }

    /// Traces every marked referent again, for those the stack dropped.
    fn rescan(&mut self) -> Result<(), Termination> {
        for index in 0..self.objects.len() {
            if self.objects.is_marked(index) {
                self.trace_object(index, &mut Scan::full())?;
                self.drain()?;
            }
        }
        for index in 0..self.shapes.len() {
            if self.shapes.is_marked(index) {
                self.trace_shape(index)?;
                self.drain()?;
            }
        }
        for index in 0..self.envs.len() {
            if self.envs.is_marked(index) {
                self.trace_env(index, &mut Scan::full())?;
                self.drain()?;
            }
        }
        Ok(())
    }

    /// Unlinks from each surviving shape the transitions to shapes about
    /// to be swept, so no transition outlives its target.
    fn prune_transitions(&mut self) -> Result<(), Termination> {
        for index in 0..self.shapes.len() {
            if !self.shapes.is_marked(index) {
                continue;
            }
            let Some(parent) = self.shapes.live_at(index) else {
                continue;
            };
            let count = parent.children;
            // Linking stops at the bound, so a count past it is corrupt,
            // and the walk is never longer.
            if count > MAX_TRANSITIONS {
                return Err(Fault::Corrupt.into());
            }
            let mut at = parent.first_child;
            let mut prev: Option<ShapeRef> = None;
            let mut kept = 0u32;
            for _ in 0..count {
                let Some(child) = at else { break };
                let next = self.shapes.get(child.0).ok_or(Fault::Corrupt)?.next_sibling;
                if self.shapes.is_marked(child.0.index) {
                    prev = Some(child);
                    kept = kept.saturating_add(1);
                } else {
                    match prev {
                        Some(p) => {
                            self.shapes.get_mut(p.0).ok_or(Fault::Corrupt)?.next_sibling = next
                        }
                        None => {
                            let gen = self.shapes.slots.get(index as usize).map(|s| s.gen);
                            let me = Ref {
                                index,
                                gen: gen.ok_or(Fault::Corrupt)?,
                            };
                            self.shapes.get_mut(me).ok_or(Fault::Corrupt)?.first_child = next
                        }
                    }
                }
                at = next;
            }
            let gen = self.shapes.slots.get(index as usize).map(|s| s.gen);
            let me = Ref {
                index,
                gen: gen.ok_or(Fault::Corrupt)?,
            };
            self.shapes.get_mut(me).ok_or(Fault::Corrupt)?.children = kept;
        }
        Ok(())
    }
}
