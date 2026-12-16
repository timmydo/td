//! The Iterator constructor, helpers and wrappers (ECMA-262 2025 §27.1).
mod zip;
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
            N::IteratorConcat => e.iterator_concat(h, a),
            N::IteratorZip | N::IteratorZipKeyed => e.iterator_zip(h, a, n == N::IteratorZipKeyed),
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

    fn iterator_count(&mut self, n: N, arg: Value) -> X<u64> {
        let skip = n == N::IteratorIncludes;
        if skip && arg.is_undefined() {
            return Ok(0);
        }
        let Some(x) = arg.as_number() else {
            return Err(self.type_error("Expected an integer"));
        };
        if x % 1.0 != 0.0 && !(skip && x.is_infinite()) {
            return Err(self.type_error("Expected an integer"));
        }
        let valid = if skip {
            (0.0..=9_007_199_254_740_991.0).contains(&x) || x == f64::INFINITY
        } else {
            (1.0..=f64::from(u32::MAX)).contains(&x)
        };
        if !valid {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid iterator count")]));
        }
        Ok(x as u64)
    }

    fn window_partial(&mut self, option: Value) -> X<bool> {
        if option.is_undefined() {
            return Ok(false);
        }
        if let Some(s) = option.string() {
            if self.heap.string_len(s)? > "allow-partial".len() {
                return Err(self.type_error("Invalid undersized option"));
            }
            self.heap.flatten(s)?;
            let text = self.heap.string(s)?;
            if text.units().eq("allow-partial".encode_utf16()) {
                return Ok(true);
            }
            if text.units().eq("only-full".encode_utf16()) {
                return Ok(false);
            }
        }
        Err(self.type_error("Invalid undersized option"))
    }

    fn iterator_operation(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let Some(o) = a.this.object() else {
            return Err(self.type_error("Iterator method requires an object"));
        };
        let arg = self.arg(a, 0)?;
        if n == N::IteratorJoin {
            return self.iterator_join(h, o, arg);
        }
        let result = match n {
            N::IteratorIncludes => self.iterator_count(n, self.arg(a, 1)?),
            N::IteratorChunks | N::IteratorWindows => self.iterator_count(n, arg),
            _ => self.iterator_argument(h, n, arg),
        };
        let count = self.close_on_throw(h, a.this, result)?;
        let partial = if n == N::IteratorWindows {
            let result = self.window_partial(self.arg(a, 1)?);
            self.close_on_throw(h, a.this, result)?
        } else {
            false
        };
        let source = self.direct_record(h, o)?;
        let transform = match n {
            N::IteratorIncludes => return self.iterator_includes(h, source, arg, count),
            N::IteratorWindows => {
                let buffer = self.new_array()?;
                self.tpush(buffer.into())?;
                Transform::Windows { buffer, partial }
            }
            N::IteratorChunks => Transform::Chunks,
            N::IteratorMap => Transform::Map(arg),
            N::IteratorFilter => Transform::Filter(arg),
            N::IteratorFlatMap => Transform::FlatMap(arg),
            N::IteratorDrop => Transform::Drop,
            N::IteratorTake => Transform::Take,
            _ => return self.iterator_consume(h, n, a, source.next, arg),
        };
        self.new_iterator_helper(source, transform, count)
    }

    fn new_iterator_helper(
        &mut self,
        source: Record,
        transform: Transform,
        count: u64,
    ) -> X<Value> {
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

    fn iterator_concat(&mut self, h: &mut dyn Host, a: &Args) -> X<Value> {
        // Capture all methods before opening any iterator. The alternating
        // pairs stay private and are traced via the helper's source record.
        let list = self.new_array()?;
        self.tpush(list.into())?;
        for i in 0..a.argc {
            self.charge(h, 1)?;
            let src = self.arg(a, i)?;
            if src.object().is_none() {
                return Err(self.type_error("Expected an iterable object"));
            }
            let method = self.iterator_method(h, src)?;
            let mark = self.tpush(method)?;
            self.array_append(list, src)?;
            self.array_append(list, method)?;
            self.trunc(mark);
        }
        self.new_iterator_helper(
            Record {
                iterator: list,
                next: U,
            },
            Transform::Concat,
            0,
        )
    }

    fn iterator_includes(
        &mut self,
        h: &mut dyn Host,
        source: Record,
        arg: Value,
        mut skip: u64,
    ) -> X<Value> {
        let it = source.iterator.into();
        while let Some(v) = self.iterator_step(h, it, source.next, true)? {
            if skip != 0 {
                skip = skip.saturating_sub(1);
                continue;
            }
            let mark = self.tpush(v)?;
            let found = self.includes_match(h, v, arg)?;
            self.trunc(mark);
            if found {
                self.iterator_close(h, it, false)?;
                return Ok(Value::bool(true));
            }
        }
        Ok(Value::bool(false))
    }

    fn includes_match(&mut self, h: &mut dyn Host, v: Value, arg: Value) -> X<bool> {
        let (Some(a), Some(b)) = (v.string(), arg.string()) else {
            return Ok((v.as_number() == Some(0.0) && arg.as_number() == Some(0.0))
                || self.same_value(v, arg)?);
        };
        if a == b {
            return Ok(true);
        }
        if self.heap.string_len(a)? != self.heap.string_len(b)?
            || (self.heap.is_atom(a)? && self.heap.is_atom(b)?)
        {
            return Ok(false);
        }
        let len = self.heap.string_len(a)?;
        let mut i = 0;
        while i < len {
            let left = self.heap.string_chunk(a, i)?;
            let right = self.heap.string_chunk(b, i)?;
            for (x, y) in left.units().zip(right.units()) {
                Self::charge_work(h, &mut self.fuel, &mut self.countdown, 1)?;
                if x != y {
                    return Ok(false);
                }
                i += 1;
            }
        }
        Ok(true)
    }

    fn iterator_join(&mut self, h: &mut dyn Host, o: ObjRef, arg: Value) -> X<Value> {
        let it = o.into();
        let sep = if arg.is_undefined() {
            self.heap.intern_str(",")?
        } else {
            let result = self.string_of(h, arg);
            self.close_on_throw(h, it, result)?
        };
        self.tpush(sep.into())?;
        let source = self.direct_record(h, o)?;
        let mut text = self.text_buffer()?;
        let mut first = true;
        while let Some(v) = self.iterator_step(h, it, source.next, true)? {
            let result = self.rooted(|e| {
                e.tpush(v)?;
                if !first {
                    e.append_string(h, &mut text, sep)?;
                }
                if !v.is_null() && !v.is_undefined() {
                    let s = e.string_of(h, v)?;
                    e.tpush(s.into())?;
                    e.append_string(h, &mut text, s)?;
                }
                Ok(())
            });
            self.close_on_throw(h, it, result)?;
            first = false;
        }
        Ok(self.heap.alloc_string(crate::StrView::Utf16(&text))?.into())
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
            self.helper_close(h, &data)?;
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
        let exhausted = data.count == 0
            && matches!(
                data.transform,
                Transform::Chunks | Transform::Windows { .. }
            );
        self.store_helper(
            obj,
            (matches!(result, Ok(Some(_))) && !exhausted).then_some(data),
        )?;
        match result? {
            Some(v) => self.iterator_result(h, v, false),
            None => self.iterator_result(h, U, true),
        }
    }

    fn helper_close(&mut self, h: &mut dyn Host, data: &Helper) -> X<()> {
        if matches!(data.transform, Transform::Zip { .. }) {
            return self.zip_close(h, data.source.iterator, false);
        }
        if matches!(data.transform, Transform::Concat) {
            if let Some(inner) = data.inner {
                self.iterator_close(h, inner.iterator.into(), false)?;
            }
            return Ok(());
        }
        let outer = data.source.iterator.into();
        if let Some(inner) = data.inner {
            let result = self.iterator_close(h, inner.iterator.into(), false);
            self.close_on_throw(h, outer, result)?;
        }
        self.iterator_close(h, outer, false)
    }

    fn concat_step(
        &mut self,
        h: &mut dyn Host,
        obj: ObjRef,
        data: &mut Helper,
    ) -> X<Option<Value>> {
        let list = data.source.iterator;
        loop {
            if let Some(inner) = data.inner {
                if let Some(v) = self.iterator_step(h, inner.iterator.into(), inner.next, true)? {
                    return Ok(Some(v));
                }
                data.inner = None;
                self.store_helper(obj, Some(*data))?;
            }
            if data.count >= u64::from(self.elements_len(list)?) {
                return Ok(None);
            }
            let index = data.count as u32;
            let src = self.element(list, index)?;
            let method = self.element(list, index + 1)?;
            data.count += 2;
            self.rooted(|e| {
                let (it, next) = e.iterator_record(h, src, method)?;
                data.inner = Some(Record {
                    iterator: it.object().ok_or_else(fault)?,
                    next,
                });
                e.store_helper(obj, Some(*data))?;
                e.array_put(list, index, U)?;
                e.array_put(list, index + 1, U)?;
                Ok(())
            })?;
        }
    }

    fn grouped_step(&mut self, h: &mut dyn Host, data: &mut Helper) -> X<Option<Value>> {
        let it = data.source.iterator.into();
        let size = data.count as u32;
        let (buffer, partial) = match data.transform {
            Transform::Windows { buffer, partial } => (buffer, partial),
            Transform::Chunks => {
                let arr = self.new_array()?;
                self.tpush(arr.into())?;
                (arr, true)
            }
            _ => return Err(fault()),
        };
        let mut len = self.elements_len(buffer)?;
        loop {
            let Some(v) = self.iterator_step(h, it, data.source.next, true)? else {
                data.count = 0;
                // At exhaustion the helper drops its private record. The
                // final short buffer can be transferred to the caller.
                return Ok((partial && len != 0 && len < size).then_some(buffer.into()));
            };
            let mark = self.tpush(v)?;
            if len == size {
                for i in 1..len {
                    self.charge(h, 1)?;
                    self.array_put(buffer, i - 1, self.element(buffer, i)?)?;
                }
                self.array_put(buffer, len - 1, v)?;
            } else {
                self.array_append(buffer, v)?;
                len += 1;
            }
            self.trunc(mark);
            if len == size {
                break;
            }
        }
        if matches!(data.transform, Transform::Chunks) {
            return Ok(Some(buffer.into()));
        }
        // Yield a copy, so writes to one window cannot affect the next.
        let out = self.new_array()?;
        self.tpush(out.into())?;
        for i in 0..len {
            self.charge(h, 1)?;
            self.array_append(out, self.element(buffer, i)?)?;
        }
        Ok(Some(out.into()))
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
            Transform::Concat => return self.concat_step(h, obj, data),
            Transform::Zip { keyed, mode } => {
                return self.zip_step(h, data.source.iterator, keyed, mode)
            }
            Transform::Windows { .. } | Transform::Chunks => return self.grouped_step(h, data),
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
