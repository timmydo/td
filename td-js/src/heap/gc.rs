//! The collector (td-js/DESIGN.md, "Collection"): precise, non-moving,
//! stop-the-world mark and sweep. Marking runs over an explicit stack,
//! never Rust recursion; a stack that cannot grow leaves what it could not
//! hold marked but untraced, and the arenas are rescanned for marked
//! referents until a pass pushes nothing it could not hold.

use super::object::{Class, Props, MAX_TRANSITIONS};
use super::{Edge, Fault, Heap, Termination};
use crate::value::{EnvRef, Ref, ShapeRef, Value, ValueKind};
use td_alloc::BudgetVec;

impl Heap {
    pub(crate) fn collect_inner(&mut self) -> Result<(), Termination> {
        self.stats.collections = self.stats.collections.saturating_add(1);
        self.mark_stack.clear();
        self.overflowed = false;
        self.mark_roots()?;
        self.drain()?;
        while self.overflowed {
            self.overflowed = false;
            self.stats.rescans = self.stats.rescans.saturating_add(1);
            self.rescan()?;
            self.drain()?;
        }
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
        Ok(())
    }

    /// Queues a referent marked for the first time; when the stack can
    /// neither take it nor grow, the rescan will find it marked.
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
            && BudgetVec::try_reserve(&mut self.mark_stack, 1).is_err()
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
            ValueKind::String => {
                let r = value.string().ok_or(Fault::Corrupt)?;
                self.strings.mark(r.0).map_err(|_| Fault::Corrupt)?;
            }
            ValueKind::Symbol => {
                let r = value.symbol().ok_or(Fault::Corrupt)?;
                if self.symbols.mark(r.0).map_err(|_| Fault::Corrupt)? {
                    // A symbol's one edge is to a string, which has none.
                    let description = self.symbols.get(r.0).and_then(|s| s.description);
                    if let Some(d) = description {
                        self.strings.mark(d.0).map_err(|_| Fault::Corrupt)?;
                    }
                }
            }
            ValueKind::Object => {
                let r = value.object().ok_or(Fault::Corrupt)?;
                if self.objects.mark(r.0).map_err(|_| Fault::Corrupt)? {
                    self.gray(Edge::Value(value));
                }
            }
            _ => {}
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
        while let Some(edge) = self.mark_stack.pop() {
            self.trace(edge)?;
        }
        Ok(())
    }

    /// Marks what a marked referent refers to.
    fn trace(&mut self, edge: Edge) -> Result<(), Termination> {
        match edge {
            Edge::Value(value) => {
                let r = value.object().ok_or(Fault::Corrupt)?;
                self.trace_object(r.0.index)
            }
            Edge::Shape(r) => self.trace_shape(r.0.index),
            Edge::Env(r) => self.trace_env(r.0.index),
        }
    }

    fn trace_object(&mut self, index: u32) -> Result<(), Termination> {
        let object = self.objects.live_at(index).ok_or(Fault::Corrupt)?;
        let len = object.len;
        let proto = object.proto;
        let env = match object.class {
            Class::Closure { env } => Some(env),
            Class::Ordinary => None,
        };
        let shape = match &object.props {
            Props::Shaped(s) => Some(*s),
            Props::Dict(_) => None,
        };
        if let Some(s) = shape {
            self.mark_shape(s)?;
        }
        if let Some(p) = proto {
            self.mark_value(p.into())?;
        }
        if let Some(e) = env {
            self.mark_env(e)?;
        }
        for slot in 0..len {
            let object = self.objects.live_at(index).ok_or(Fault::Corrupt)?;
            let value = object.slot(slot).ok_or(Fault::Corrupt)?;
            let key = match &object.props {
                Props::Dict(dict) => dict.entries.get(slot as usize).and_then(|e| e.key),
                Props::Shaped(_) => None,
            };
            self.mark_value(value)?;
            if let Some(key) = key {
                self.mark_value(key.value())?;
            }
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

    fn trace_env(&mut self, index: u32) -> Result<(), Termination> {
        let env = self.envs.live_at(index).ok_or(Fault::Corrupt)?;
        let parent = env.parent;
        let len = env.slots.len();
        if let Some(p) = parent {
            self.mark_env(p)?;
        }
        for slot in 0..len {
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
                self.trace_object(index)?;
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
                self.trace_env(index)?;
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
