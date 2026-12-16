//! The Iterator constructor, helpers and wrappers (ECMA-262 2025 §27.1).
use super::super::natives::{Args, Native as N};
use super::{fault, Abrupt, Class, Engine, ErrorKind, Host, ObjRef, Own, Piece, Value, I, X};
use crate::heap::iterator::{Helper, Record, State, Transform};

const U: Value = Value::UNDEFINED;

impl Engine {
    pub(crate) fn iterator_helper_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| match n {
            N::IteratorCtor => {
                if a.new_target.is_undefined() || a.new_target == a.callee {
                    return Err(e.type_error("Iterator is an abstract constructor"));
                }
                Ok(
                    e.construct_from(h, a.new_target, I::IteratorProto, Class::Ordinary)?
                        .into(),
                )
            }
            N::IteratorFrom => e.iterator_from(h, e.arg(a, 0)?),
            N::IteratorWrapperNext | N::IteratorWrapperReturn => {
                e.wrapper_resume(h, a.this, n == N::IteratorWrapperReturn)
            }
            N::IteratorHelperNext | N::IteratorHelperReturn => {
                e.helper_resume(h, a.this, n == N::IteratorHelperReturn)
            }
            N::IteratorGetConstructor => e.intr(I::IteratorCtor),
            N::IteratorGetTag => Ok(e.heap.intern_str("Iterator")?.into()),
            N::IteratorSetConstructor | N::IteratorSetTag => e.iterator_setter(h, n, a),
            _ => e.iterator_operation(h, n, a),
        })
    }

    /// SetterThatIgnoresPrototypeProperties.
    fn iterator_setter(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let Some(o) = a.this.object() else {
            return Err(self.type_error("Iterator setter requires an object"));
        };
        if o == self.intr_obj(I::IteratorProto)? {
            return Err(self.type_error("Cannot assign on Iterator.prototype"));
        }
        let v = self.arg(a, 0)?;
        let key = if n == N::IteratorSetConstructor {
            self.intr_key(I::Constructor)?
        } else {
            self.sym_key(I::SymToStringTag)?
        };
        if matches!(self.get_own_property(h, o, key)?, Own::None) {
            if !self.define_data(h, a.this, key, v)? {
                return Err(self.type_error("Cannot create property"));
            }
        } else {
            self.set(h, a.this, key, v, true)?;
        }
        Ok(U)
    }

    /// GetIteratorDirect. The caller roots the object, and this roots
    /// the cached next method even if a getter created it.
    fn direct_record(&mut self, h: &mut dyn Host, iterator: ObjRef) -> X<Record> {
        let next = self.get(h, iterator.into(), self.intr_key(I::Next)?)?;
        self.tpush(next)?;
        Ok(Record { iterator, next })
    }

    fn flattenable(&mut self, h: &mut dyn Host, src: Value, strings: bool) -> X<Record> {
        if src.object().is_none() && !(strings && src.string().is_some()) {
            return Err(self.type_error("Expected an iterable or iterator"));
        }
        if let Some(method) = self.get_method(h, src, self.sym_key(I::SymIterator)?)? {
            let (it, next) = self.iterator_record(h, src, method)?;
            Ok(Record {
                iterator: it.object().ok_or_else(fault)?,
                next,
            })
        } else if let Some(iterator) = src.object() {
            self.direct_record(h, iterator)
        } else {
            Err(self.type_error("String is not iterable"))
        }
    }

    fn iterator_from(&mut self, h: &mut dyn Host, src: Value) -> X<Value> {
        let record = self.flattenable(h, src, true)?;
        let it = record.iterator.into();
        if self.ordinary_has_instance(h, self.intr(I::IteratorCtor)?, it)? {
            return Ok(it);
        }
        let p = self.intr_obj(I::IteratorWrapperProto)?;
        Ok(self
            .heap
            .alloc_class(Some(p), Class::IteratorWrapper(record))?
            .into())
    }

    fn wrapper_resume(&mut self, h: &mut dyn Host, this: Value, ret: bool) -> X<Value> {
        let Some(Class::IteratorWrapper(record)) =
            this.object().map(|o| self.heap.class(o)).transpose()?
        else {
            return Err(self.type_error("Incompatible iterator wrapper receiver"));
        };
        let it = record.iterator.into();
        if !ret {
            return self.call(h, record.next, it, &[]);
        }
        if let Some(f) = self.get_method(h, it, self.intr_key(I::Return)?)? {
            self.call(h, f, it, &[])
        } else {
            self.iterator_result(h, U, true)
        }
    }

    fn close_on_throw<T>(&mut self, h: &mut dyn Host, it: Value, result: X<T>) -> X<T> {
        if matches!(result, Err(Abrupt::Throw)) {
            self.iterator_close(h, it, true)?;
        }
        result
    }

    // Validate before GetIteratorDirect. Even here, errors close the receiver.
    fn iterator_argument(&mut self, h: &mut dyn Host, n: N, arg: Value) -> X<u64> {
        if matches!(n, N::IteratorTake | N::IteratorDrop) {
            let limit = self.number_of(h, arg)?;
            // ToIntegerOrInfinity truncates fractions toward zero. Only
            // positive infinity saturates to the u64::MAX sentinel.
            if limit.is_nan()
                || limit <= -1.0
                || (limit.is_finite() && limit > 9_007_199_254_740_991.0)
            {
                return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid iterator limit")]));
            }
            return Ok(limit as u64);
        }
        if n != N::IteratorToArray && !self.callable(arg)? {
            return Err(self.type_error("Iterator callback is not callable"));
        }
        Ok(0)
    }

    fn iterator_operation(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let Some(o) = a.this.object() else {
            return Err(self.type_error("Iterator method requires an object"));
        };
        let arg = self.arg(a, 0)?;
        let result = self.iterator_argument(h, n, arg);
        let count = self.close_on_throw(h, a.this, result)?;
        let source = self.direct_record(h, o)?;
        let transform = match n {
            N::IteratorMap => Transform::Map(arg),
            N::IteratorFilter => Transform::Filter(arg),
            N::IteratorFlatMap => Transform::FlatMap(arg),
            N::IteratorDrop => Transform::Drop,
            N::IteratorTake => Transform::Take,
            _ => return self.iterator_consume(h, n, a, source.next, arg),
        };
        let helper = Helper {
            source,
            transform,
            state: State::Start,
            count,
            inner: None,
        };
        let p = self.intr_obj(I::IteratorHelperProto)?;
        Ok(self
            .heap
            .alloc_class(Some(p), Class::IteratorHelper(Some(helper)))?
            .into())
    }

    fn iterator_consume(
        &mut self,
        h: &mut dyn Host,
        n: N,
        a: &Args,
        next: Value,
        f: Value,
    ) -> X<Value> {
        let it = a.this;
        if n == N::IteratorToArray {
            let arr = self.new_array()?;
            self.tpush(arr.into())?;
            while let Some(v) = self.iterator_step(h, it, next, true)? {
                let mark = self.tpush(v)?;
                self.array_append(arr, v)?;
                self.trunc(mark);
            }
            return Ok(arr.into());
        }

        let mut index = 0u64;
        let mut acc = U;
        if n == N::IteratorReduce {
            if a.argc > 1 {
                acc = self.arg(a, 1)?;
            } else {
                acc = self
                    .iterator_step(h, it, next, true)?
                    .ok_or_else(|| self.type_error("Reduce of empty iterator"))?;
                index = 1;
            }
        }
        let slot = self.tpush(acc)?;
        while let Some(v) = self.iterator_step(h, it, next, true)? {
            let mark = self.tpush(v)?;
            let i = Value::number(index as f64);
            let result = if n == N::IteratorReduce {
                self.call(h, f, U, &[acc, v, i])
            } else {
                self.call(h, f, U, &[v, i])
            };
            let out = self.close_on_throw(h, it, result)?;
            match n {
                N::IteratorReduce => {
                    acc = out;
                    self.set_abs(slot, acc)?;
                }
                N::IteratorForEach => (),
                N::IteratorEvery | N::IteratorFind | N::IteratorSome => {
                    let matched = self.truthy(out)?;
                    if matched != (n == N::IteratorEvery) {
                        self.iterator_close(h, it, false)?;
                        return Ok(if n == N::IteratorFind {
                            v
                        } else {
                            Value::bool(matched)
                        });
                    }
                }
                _ => return Err(fault()),
            }
            self.trunc(mark);
            index = index.saturating_add(1);
        }
        Ok(match n {
            N::IteratorEvery => Value::bool(true),
            N::IteratorSome => Value::bool(false),
            _ => acc,
        })
    }
}

impl Engine {
    fn store_helper(&mut self, obj: ObjRef, state: Option<Helper>) -> X<()> {
        let Class::IteratorHelper(dest) = self.heap.class_mut(obj)? else {
            return Err(fault());
        };
        *dest = state;
        Ok(())
    }

    fn helper_resume(&mut self, h: &mut dyn Host, this: Value, ret: bool) -> X<Value> {
        let Some(obj) = this.object() else {
            return Err(self.type_error("Incompatible iterator helper receiver"));
        };
        let Class::IteratorHelper(state) = self.heap.class(obj)? else {
            return Err(self.type_error("Incompatible iterator helper receiver"));
        };
        let Some(mut data) = *state else {
            return self.iterator_result(h, U, true);
        };
        if data.state == State::Executing {
            return Err(self.type_error("Iterator helper is already executing"));
        }
        if ret && data.state == State::Start {
            // A never-started generator is already complete during close.
            let it = data.source.iterator.into();
            self.tpush(it)?;
            self.store_helper(obj, None)?;
            self.iterator_close(h, it, false)?;
            return self.iterator_result(h, U, true);
        }
        data.state = State::Executing;
        self.store_helper(obj, Some(data))?;
        let result = if ret {
            self.helper_close(h, &data).map(|()| None)
        } else {
            self.helper_advance(h, obj, &mut data)
        };
        data.state = State::Suspended;
        self.store_helper(obj, matches!(result, Ok(Some(_))).then_some(data))?;
        match result? {
            Some(v) => self.iterator_result(h, v, false),
            None => self.iterator_result(h, U, true),
        }
    }

    fn helper_close(&mut self, h: &mut dyn Host, data: &Helper) -> X<()> {
        let outer = data.source.iterator.into();
        if let Some(inner) = data.inner {
            let result = self.iterator_close(h, inner.iterator.into(), false);
            self.close_on_throw(h, outer, result)?;
        }
        self.iterator_close(h, outer, false)
    }

    fn helper_advance(
        &mut self,
        h: &mut dyn Host,
        obj: ObjRef,
        data: &mut Helper,
    ) -> X<Option<Value>> {
        let outer = data.source.iterator.into();
        let next = data.source.next;
        let f = match data.transform {
            Transform::Take => {
                if data.count == 0 {
                    self.iterator_close(h, outer, false)?;
                    return Ok(None);
                }
                if data.count != u64::MAX {
                    data.count -= 1;
                }
                return self.iterator_step(h, outer, next, true);
            }
            Transform::Drop => {
                while data.count > 0 {
                    if self.iterator_step(h, outer, next, false)?.is_none() {
                        return Ok(None);
                    }
                    if data.count != u64::MAX {
                        data.count -= 1;
                    }
                }
                return self.iterator_step(h, outer, next, true);
            }
            Transform::Map(f) | Transform::Filter(f) | Transform::FlatMap(f) => f,
        };
        loop {
            if let Some(inner) = data.inner {
                let step = self.iterator_step(h, inner.iterator.into(), inner.next, true);
                if let Some(v) = self.close_on_throw(h, outer, step)? {
                    return Ok(Some(v));
                }
                data.inner = None;
                self.store_helper(obj, Some(*data))?;
            }
            let Some(v) = self.iterator_step(h, outer, next, true)? else {
                return Ok(None);
            };
            let index = Value::number(data.count as f64);
            data.count = data.count.saturating_add(1);
            let result = self.rooted(|e| {
                e.tpush(v)?;
                let mapped = e.call(h, f, U, &[v, index])?;
                match data.transform {
                    Transform::Map(_) => Ok(Some(mapped)),
                    Transform::Filter(_) => Ok(e.truthy(mapped)?.then_some(v)),
                    Transform::FlatMap(_) => {
                        e.tpush(mapped)?;
                        data.inner = Some(e.flattenable(h, mapped, false)?);
                        // Keep both edges visible to GC before stepping the inner.
                        e.store_helper(obj, Some(*data))?;
                        Ok(None)
                    }
                    _ => Err(fault()),
                }
            });
            if let Some(value) = self.close_on_throw(h, outer, result)? {
                return Ok(Some(value));
            }
        }
    }
}
