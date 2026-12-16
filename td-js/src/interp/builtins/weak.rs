//! Weak references and deferred finalization (§26).
use super::super::{
    fault,
    natives::{Args, Native as N},
    Class, Engine, Entered, Fault, Host, Outcome, Termination, Value, I, NO_REG, X,
};
use crate::heap::{collection::Kind, object::Cell, Edge};
use td_alloc::BudgetVec;

const U: Value = Value::UNDEFINED;

impl Engine {
    fn keep(&mut self, h: &mut dyn Host, value: Value) -> X<()> {
        // A deref result may have no independent root.
        self.tpush(value)?;
        let set = if let Some(o) = self.intr(I::Kept)?.object() {
            o
        } else {
            let o = self.new_collection(Kind::Set, self.intr_obj(I::SetProto)?)?;
            self.set_intr(I::Kept, o.into())?;
            o
        };
        self.collection_put(h, set, value, U)
    }

    pub(crate) fn clear_kept(&mut self) -> Result<(), Termination> {
        let Ok(kept) = self.intr(I::Kept) else {
            return Err(Fault::Corrupt.into());
        };
        if !kept.is_undefined() {
            self.set_intr(I::Kept, U)
                .map_err(|_| Termination::Fault(Fault::Corrupt))?;
        }
        Ok(())
    }

    pub(crate) fn weak_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.weak_method(h, n, a))
    }

    fn weak_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let key = self.arg(a, 0)?;
        match n {
            N::WeakRefCtor => {
                if a.new_target.is_undefined() || !self.can_be_held_weakly(key)? {
                    return Err(self.type_error("Invalid WeakRef construction"));
                }
                let proto = self.proto_from_ctor(h, a.new_target, I::WeakRefProto)?;
                let o = self.heap.alloc_class(Some(proto), Class::WeakRef(key))?;
                self.tpush(o.into())?;
                self.keep(h, key)?;
                return Ok(o.into());
            }
            N::RegistryCtor => {
                if a.new_target.is_undefined() || !self.callable(key)? {
                    return Err(self.type_error("Invalid FinalizationRegistry construction"));
                }
                let cells = self.heap.retry(|heap| Ok(BudgetVec::new(heap.budget())?))?;
                let proto = self.proto_from_ctor(h, a.new_target, I::RegistryProto)?;
                return Ok(self
                    .heap
                    .alloc_class(
                        Some(proto),
                        Class::Registry {
                            callback: key,
                            cells,
                            pending: 0,
                            next: None,
                        },
                    )?
                    .into());
            }
            N::Deref => {
                if let Some(o) = a.this.object() {
                    if let Class::WeakRef(target) = self.heap.class(o)? {
                        let target = *target;
                        if !target.is_undefined() {
                            self.keep(h, target)?;
                        }
                        return Ok(target);
                    }
                }
                return Err(self.type_error("Incompatible WeakRef receiver"));
            }
            _ => {}
        }
        let Some(o) = a.this.object() else {
            return Err(self.type_error("Incompatible registry receiver"));
        };
        let Class::Registry { cells, .. } = self.heap.class(o)? else {
            return Err(self.type_error("Incompatible registry receiver"));
        };
        let len = cells.len();
        if !self.can_be_held_weakly(key)? {
            return Err(self.type_error("Invalid weak key"));
        }
        match n {
            N::Register => {
                let held = self.arg(a, 1)?;
                let token = self.arg(a, 2)?;
                if held == key || !token.is_undefined() && !self.can_be_held_weakly(token)? {
                    return Err(self.type_error("Invalid finalization registration"));
                }
                let cell = Cell {
                    target: key,
                    held,
                    token,
                };
                self.heap.safepoint()?;
                self.heap.retry(|heap| {
                    let Class::Registry { cells, .. } = heap.class_mut(o)? else {
                        return Err(Fault::Corrupt.into());
                    };
                    Ok(cells.try_push(cell)?)
                })?;
                Ok(U)
            }
            N::Unregister => {
                self.charge_collection(h, len)?;
                let Class::Registry { cells, pending, .. } = self.heap.class_mut(o)? else {
                    return Err(fault());
                };
                let mut out = 0;
                for i in 0..len {
                    let c = *cells.get(i).ok_or_else(fault)?;
                    if c.token == key {
                        if c.target.is_undefined() {
                            *pending = pending.checked_sub(1).ok_or_else(fault)?;
                        }
                    } else {
                        *cells.get_mut(out).ok_or_else(fault)? = c;
                        out += 1;
                    }
                }
                cells.truncate(out);
                Cell::trim(cells);
                Ok(Value::bool(out < len))
            }
            _ => Err(fault()),
        }
    }

    /// Between turns the host can schedule cleanup without inspecting
    /// the heap. Unregistering the last cell can leave an empty wakeup.
    pub fn cleanup_pending(&self) -> bool {
        !self.running && self.dead.is_none() && self.heap.cleanup_pending()
    }

    /// Start one optional cleanup task between turns. Resume a suspended
    /// callback normally. Collection never invokes user code.
    pub fn run_cleanup(
        &mut self,
        host: &mut dyn Host,
        fuel: u64,
    ) -> Result<Option<Outcome>, Termination> {
        self.idle()?;
        if let Err(e) = self.check_host(host) {
            return self.finish(Err(e)).map(Some);
        }
        let (callback, held) = match self.heap.take_cleanup() {
            Ok(Some(pair)) => pair,
            Ok(None) => return Ok(None),
            Err(t) => return self.finish(Err(t.into())).map(Some),
        };
        self.running = true;
        self.begin_slice(fuel);
        let entered = self.enter_cleanup(host, callback, held);
        let outcome = match entered {
            Ok(Entered::Frame) => return self.run_slice(host).map(Some),
            Ok(Entered::Value(v)) => self.finish(Ok(v))?,
            Err(e) => self.finish(Err(e))?,
        };
        if outcome != Outcome::Suspended {
            self.begin_jobs(host, outcome)?;
            return self.run_slice(host).map(Some);
        }
        Ok(Some(outcome))
    }

    fn enter_cleanup(&mut self, host: &mut dyn Host, callback: Value, held: Value) -> X<Entered> {
        let base = self.heap.pinned(&[Edge::Value(held)], |heap| {
            let base = heap.push_register(callback)?;
            heap.push_register(U)?;
            heap.push_register(U)?;
            heap.push_register(held)?;
            Ok(base)
        })?;
        self.enter(host, base, 1, NO_REG, false)
    }
}
