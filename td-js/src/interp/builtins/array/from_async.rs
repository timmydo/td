//! Array.fromAsync. One pending reaction owns the builder at a time.
use super::{fault, number, Args, Class, Engine, Host, Value, I, MAX, X};
use crate::heap::iterator::AsyncArray;
use crate::heap::promise::{ArrayStep, Reaction};
use crate::interp::Abrupt;
use crate::ObjRef;

const U: Value = Value::UNDEFINED;

#[derive(Clone, Copy)]
struct Build {
    target: ObjRef,
    state: ObjRef,
}

impl Engine {
    pub(super) fn array_from_async(&mut self, h: &mut dyn Host, a: &Args) -> X<Value> {
        let target = self.pending_promise()?;
        self.tpush(target.into())?;
        let result = self.start_array(h, a, target);
        self.array_completion(h, target, result)?;
        Ok(target.into())
    }

    fn array_completion(&mut self, h: &mut dyn Host, target: ObjRef, result: X<()>) -> X<()> {
        if result == Err(Abrupt::Throw) {
            let reason = core::mem::replace(&mut self.heap.thrown, U);
            self.reject_promise(h, target, reason)
        } else {
            result
        }
    }

    fn start_array(&mut self, h: &mut dyn Host, a: &Args, target: ObjRef) -> X<()> {
        let src = self.arg(a, 0)?;
        let mapper = self.arg(a, 1)?;
        if !mapper.is_undefined() && !self.callable(mapper)? {
            return Err(self.type_error("Array.fromAsync mapper is not callable"));
        }
        let iter = if let Some(f) = self.get_method(h, src, self.sym_key(I::SymAsyncIterator)?)? {
            Some(self.iterator_record(h, src, f)?)
        } else if let Some(f) = self.get_method(h, src, self.sym_key(I::SymIterator)?)? {
            Some(self.adapt_iterator(h, src, f)?)
        } else {
            None
        };
        let (source, next, length) = if let Some((it, next)) = iter {
            (it.object().ok_or_else(fault)?, next, None)
        } else {
            let obj = self.object_of(src)?;
            self.tpush(obj.into())?;
            (obj, U, Some(self.length_of(h, obj.into())? as u64))
        };
        let output = if self.constructor(h, a.this)? {
            if let Some(len) = length {
                self.invoke(h, a.this, U, &[number(len)], true)?
            } else {
                self.invoke(h, a.this, U, &[], true)?
            }
        } else {
            self.sized_array(h, length.unwrap_or(0))?
        };
        self.tpush(output)?;
        let data = AsyncArray {
            source,
            next,
            output,
            mapper,
            receiver: self.arg(a, 2)?,
            index: 0,
            length,
        };
        let state = self.heap.alloc_class(None, Class::AsyncArray(data))?;
        self.tpush(state.into())?;
        self.advance_array(h, Build { target, state }, data)
    }

    fn await_array(&mut self, h: &mut dyn Host, build: Build, step: ArrayStep, v: Value) -> X<()> {
        self.tpush(v)?;
        let p = self.intrinsic_promise_resolve(h, v)?;
        self.attach_reaction(
            p,
            Reaction::ArrayFromAsync {
                target: build.target,
                state: build.state,
                step,
            },
        )
    }

    fn advance_array(&mut self, h: &mut dyn Host, build: Build, data: AsyncArray) -> X<()> {
        if let Some(len) = data.length {
            if data.index == len {
                return self.finish_array(h, build, data);
            }
            let item = self.read_item(h, data.source.into(), data.index)?;
            self.await_array(h, build, ArrayStep::Item, item)
        } else {
            if data.index == MAX {
                let error = self.type_error("Too many items");
                return self.array_item_error(h, build, data, error);
            }
            let result = self.call(h, data.next, data.source.into(), &[])?;
            self.await_array(h, build, ArrayStep::Next, result)
        }
    }

    fn finish_array(&mut self, h: &mut dyn Host, build: Build, data: AsyncArray) -> X<()> {
        self.write_length(h, data.output, data.index)?;
        self.resolve_promise(h, build.target, data.output)
    }

    pub(crate) fn resume_array(
        &mut self,
        h: &mut dyn Host,
        target: ObjRef,
        state: ObjRef,
        step: ArrayStep,
        v: Value,
        rejected: bool,
    ) -> X<()> {
        let Class::AsyncArray(data) = self.heap.class(state)? else {
            return Err(fault());
        };
        let data = *data;
        let build = Build { target, state };
        let result = (|| {
            if rejected {
                if matches!(step, ArrayStep::Mapped) {
                    self.heap.thrown = v;
                    return self.array_item_error(h, build, data, Abrupt::Throw);
                }
                return self.reject_promise(h, target, v);
            }
            // An async iterator supplies the final value. The adapter
            // already awaited synchronous iterators' values.
            let item = if matches!(step, ArrayStep::Next) {
                let Some(item) = self.iterator_value(h, v, true)? else {
                    return self.finish_array(h, build, data);
                };
                item
            } else {
                v
            };
            self.tpush(item)?;
            if !matches!(step, ArrayStep::Mapped) && !data.mapper.is_undefined() {
                let mapped = self
                    .call(h, data.mapper, data.receiver, &[item, number(data.index)])
                    .and_then(|v| self.await_array(h, build, ArrayStep::Mapped, v));
                return match mapped {
                    Err(err) => self.array_item_error(h, build, data, err),
                    Ok(()) => Ok(()),
                };
            }
            if let Err(err) = self.write_at(h, data.output, data.index, Some(item), true) {
                return self.array_item_error(h, build, data, err);
            }
            let Class::AsyncArray(slot) = self.heap.class_mut(state)? else {
                return Err(fault());
            };
            slot.index += 1;
            let next = *slot;
            self.advance_array(h, build, next)
        })();
        self.array_completion(h, target, result)
    }

    // AsyncIteratorClose with an existing abrupt completion. Cleanup
    // may suspend or fail, but cannot replace the original exception.
    fn array_item_error(
        &mut self,
        h: &mut dyn Host,
        build: Build,
        data: AsyncArray,
        err: Abrupt,
    ) -> X<()> {
        if err != Abrupt::Throw || data.length.is_some() {
            return Err(err);
        }
        let reason = core::mem::replace(&mut self.heap.thrown, U);
        self.tpush(reason)?;
        let it = data.source.into();
        let close = (|| {
            let Some(f) = self.get_method(h, it, self.intr_key(I::Return)?)? else {
                return self.reject_promise(h, build.target, reason);
            };
            let result = self.call(h, f, it, &[])?;
            self.tpush(result)?;
            let p = self.intrinsic_promise_resolve(h, result)?;
            self.attach_reaction(
                p,
                Reaction::RejectAfterClose {
                    target: build.target,
                    reason,
                },
            )
        })();
        if close == Err(Abrupt::Throw) {
            self.heap.thrown = reason;
        }
        close
    }
}
