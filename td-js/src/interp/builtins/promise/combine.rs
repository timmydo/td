//! Promise.all, allSettled, any and race (§27.2.4).
use super::{
    fault, Abrupt, Attrs, Capability, Capture, Class, Engine, Host, ObjRef, PropertyKey, Record,
    Value, I, N, U, X,
};
use crate::interp::props::{Keys, Own};

impl Engine {
    pub(super) fn combine(&mut self, h: &mut dyn Host, n: N, c: Value, src: Value) -> X<Value> {
        let cap = self.capability(h, c)?;
        match self.perform_combine(h, n, c, src, cap) {
            Err(Abrupt::Throw) => {
                let reason = self.take_exception()?;
                self.call(h, cap.reject, U, &[reason])?;
            }
            r => r?,
        }
        Ok(cap.promise)
    }

    fn perform_combine(
        &mut self,
        h: &mut dyn Host,
        n: N,
        c: Value,
        src: Value,
        cap: Capability,
    ) -> X<()> {
        let resolve = self.get(h, c, self.intr_key(I::Resolve)?)?;
        if !self.callable(resolve)? {
            return Err(self.type_error("Promise resolve must be callable"));
        }
        self.tpush(resolve)?;
        let keyed = matches!(n, N::PromiseAllKeyed | N::PromiseAllSettledKeyed);
        let method = if keyed {
            U
        } else {
            let method = self.iterator_method(h, src)?;
            self.tpush(method)?;
            method
        };
        if n == N::PromiseRace {
            self.consume_iterable(h, src, method, |e, h, v, _| {
                let item = e.call(h, resolve, c, &[v])?;
                e.tpush(item)?;
                e.invoke_then(h, item, &[cap.resolve, cap.reject])?;
                Ok(())
            })?;
            return Ok(());
        }

        // One extra count prevents a synchronous thenable from finishing
        // the group before iteration ends. Holes stand for pending items.
        let values = self.new_array()?;
        let finish = if n == N::PromiseAny {
            cap.reject
        } else {
            cap.resolve
        };
        let group = self.heap.alloc_class(
            None,
            Class::Promise(Record::Group {
                kind: n,
                values,
                remaining: 1,
                finish,
            }),
        )?;
        self.tpush(group.into())?;
        let visit = |e: &mut Self, h: &mut dyn Host, v, _| {
            let index = e.elements_len(values)?;
            e.array_append(values, Value::HOLE)?;
            let item = e.call(h, resolve, c, &[v])?;
            e.tpush(item)?;
            let capture = Capture::Element { group, index };
            let yes = if n == N::PromiseAny {
                cap.resolve
            } else {
                e.promise_function(N::PromiseOnValue, capture)?
            };
            let no = if matches!(n, N::PromiseAll | N::PromiseAllKeyed) {
                cap.reject
            } else {
                e.promise_function(N::PromiseOnReason, capture)?
            };
            let Record::Group { remaining, .. } = e.record_mut(group)? else {
                return Err(fault());
            };
            *remaining = remaining.checked_add(1).ok_or_else(fault)?;
            e.invoke_then(h, item, &[yes, no])?;
            Ok(())
        };
        if keyed {
            let Some(obj) = src.object() else {
                return Err(self.type_error("Expected an object"));
            };
            let keys = self.own_keys_list(h, obj, Keys::All)?;
            self.tpush(keys.into())?;
            for i in 0..self.elements_len(keys)? {
                self.charge(h, 1)?;
                let name = self.element(keys, i)?;
                let key = Self::key_from_list(name)?;
                match self.get_own_property(h, obj, key)? {
                    Own::Data(_, attrs) | Own::Accessor(_, _, attrs)
                        if attrs.has(Attrs::ENUMERABLE) => {}
                    _ => continue,
                }
                self.rooted(|e| {
                    // Keys precede their result slots so settlement order
                    // cannot affect property order or expose pending entries.
                    e.array_append(values, name)?;
                    let v = e.get(h, src, key)?;
                    e.tpush(v)?;
                    visit(e, h, v, u64::from(i))
                })?;
            }
        } else {
            self.consume_iterable(h, src, method, visit)?;
        }
        self.finish_element(h, group, true)?;
        Ok(())
    }

    pub(super) fn combine_element(
        &mut self,
        h: &mut dyn Host,
        group: ObjRef,
        index: u32,
        v: Value,
        rejected: bool,
    ) -> X<Value> {
        let Record::Group {
            kind,
            values,
            remaining,
            ..
        } = self.promise_record(group)?
        else {
            return Err(fault());
        };
        // Once delivered, script can change the array in arbitrary ways.
        if remaining == 0 || self.element(values, index)? != Value::HOLE {
            return Ok(U);
        }
        let value = if matches!(kind, N::PromiseAllSettled | N::PromiseAllSettledKeyed) {
            let obj = self
                .heap
                .alloc_object(Some(self.intr_obj(I::ObjectProto)?))?;
            self.tpush(obj.into())?;
            let (name, key) = if rejected {
                ("rejected", I::Reason)
            } else {
                ("fulfilled", I::Value)
            };
            let status = self.heap.intern_str(name)?;
            self.heap.define_own(
                obj,
                PropertyKey::String(self.intr_atom(I::Status)?),
                status.into(),
                Attrs::DEFAULT,
            )?;
            self.heap.define_own(
                obj,
                PropertyKey::String(self.intr_atom(key)?),
                v,
                Attrs::DEFAULT,
            )?;
            obj.into()
        } else {
            v
        };
        self.array_put(values, index, value)?;
        self.finish_element(h, group, false)
    }

    fn finish_element(&mut self, h: &mut dyn Host, group: ObjRef, iteration_end: bool) -> X<Value> {
        let Record::Group {
            kind,
            values,
            remaining,
            finish,
        } = self.record_mut(group)?
        else {
            return Err(fault());
        };
        *remaining = remaining.checked_sub(1).ok_or_else(fault)?;
        if *remaining != 0 {
            return Ok(U);
        }
        let (kind, values, finish) = (*kind, *values, *finish);
        let arg = if matches!(kind, N::PromiseAllKeyed | N::PromiseAllSettledKeyed) {
            let result = self.heap.alloc_object(None)?;
            self.tpush(result.into())?;
            for i in (0..self.elements_len(values)?).step_by(2) {
                self.charge(h, 1)?;
                let key = Self::key_from_list(self.element(values, i)?)?;
                let v = self.element(values, i + 1)?;
                if !self.define_data(h, result.into(), key, v)? {
                    return Err(fault());
                }
            }
            result.into()
        } else if kind == N::PromiseAny {
            let proto = self.intr_obj(I::AggregateErrorProto)?;
            let error = self.heap.alloc_class(Some(proto), Class::Error)?;
            self.tpush(error.into())?;
            let hidden = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            self.heap.define_own(
                error,
                PropertyKey::String(self.intr_atom(I::Errors)?),
                values.into(),
                hidden,
            )?;
            if iteration_end {
                self.heap.thrown = error.into();
                return Err(Abrupt::Throw);
            }
            error.into()
        } else {
            values.into()
        };
        self.call(h, finish, U, &[arg])
    }
}
