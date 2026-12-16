//! Synchronous iteration (§7.4).
use super::super::natives::{Args, Native as N};
use super::{fault, Abrupt, Class, Engine, Host, Key, Own, Value, I, X};
use crate::heap::object::Iteration;

impl Engine {
    pub(crate) fn iterator_method(&mut self, h: &mut dyn Host, src: Value) -> X<Value> {
        self.get_method(h, src, self.sym_key(I::SymIterator)?)?
            .ok_or_else(|| self.type_error("Value is not iterable"))
    }

    /// GetIteratorFromMethod. Keep both parts rooted until the caller is
    /// done with them or moves them to the current frame.
    pub(crate) fn iterator_record(
        &mut self,
        h: &mut dyn Host,
        src: Value,
        method: Value,
    ) -> X<(Value, Value)> {
        let it = self.call(h, method, src, &[])?;
        if it.object().is_none() {
            return Err(self.type_error("Iterator is not an object"));
        }
        self.tpush(it)?;
        let next = self.get(h, it, self.intr_key(I::Next)?)?;
        self.tpush(next)?;
        Ok((it, next))
    }

    pub(crate) fn check_iter_result(&mut self, result: Value) -> X<()> {
        if result.object().is_none() {
            return Err(self.type_error("Iterator result is not an object"));
        }
        Ok(())
    }

    pub(crate) fn iterator_step(
        &mut self,
        h: &mut dyn Host,
        it: Value,
        next: Value,
        read: bool,
    ) -> X<Option<Value>> {
        self.charge(h, 1)?;
        let result = self.call(h, next, it, &[])?;
        self.rooted(|e| {
            e.tpush(result)?;
            e.iterator_value(h, result, read)
        })
    }

    pub(crate) fn iterator_value(
        &mut self,
        h: &mut dyn Host,
        result: Value,
        read: bool,
    ) -> X<Option<Value>> {
        self.check_iter_result(result)?;
        let done = self.get(h, result, self.intr_key(I::Done)?)?;
        if self.truthy(done)? {
            Ok(None)
        } else if read {
            Ok(Some(self.get(h, result, self.intr_key(I::Value)?)?))
        } else {
            Ok(Some(Value::UNDEFINED))
        }
    }

    pub(crate) fn iterator_close(&mut self, h: &mut dyn Host, it: Value, throwing: bool) -> X<()> {
        self.rooted(|e| {
            let prior = e.heap.thrown;
            if throwing {
                e.tpush(prior)?;
            }
            let r = (|| {
                if let Some(f) = e.get_method(h, it, e.intr_key(I::Return)?)? {
                    let out = e.call(h, f, it, &[])?;
                    if !throwing && out.object().is_none() {
                        return Err(e.type_error("Iterator return result is not an object"));
                    }
                }
                Ok(())
            })();
            if throwing {
                e.heap.thrown = prior;
                if r == Err(Abrupt::Throw) {
                    return Ok(());
                }
            }
            r
        })
    }
}

impl Engine {
    /// A callback or a failed write closes the iterator. A failed step
    /// propagates directly. The caller roots the record for the loop.
    pub(super) fn consume_iterable(
        &mut self,
        h: &mut dyn Host,
        src: Value,
        method: Value,
        mut visit: impl FnMut(&mut Self, &mut dyn Host, Value, u64) -> X<()>,
    ) -> X<u64> {
        let (it, next) = self.iterator_record(h, src, method)?;
        let mut index = 0;
        loop {
            let r = if index == (1 << 53) - 1 {
                Err(self.type_error("Too many items"))
            } else {
                let Some(value) = self.iterator_step(h, it, next, true)? else {
                    return Ok(index);
                };
                self.rooted(|e| {
                    e.tpush(value)?;
                    visit(e, h, value, index)
                })
            };
            if r == Err(Abrupt::Throw) {
                self.iterator_close(h, it, true)?;
            }
            r?;
            index += 1;
        }
    }

    pub(crate) fn iterator_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| match n {
            N::ArrayNext | N::StringNext => e.iterator_next(h, a.this, n == N::StringNext),
            N::ObjectFromEntries | N::ObjectGroupBy => e.collect_object(h, n, a),
            _ => {
                let kind = match n {
                    N::ArrayKeys => Iteration::Keys,
                    N::ArrayValues => Iteration::Values,
                    N::ArrayEntries => Iteration::Entries,
                    N::StringIterator => Iteration::String,
                    _ => return Err(fault()),
                };
                let (target, proto) = if kind == Iteration::String {
                    if a.this.is_undefined() || a.this.is_null() {
                        return Err(e.type_error("String method requires a receiver"));
                    }
                    (e.flat_string(h, a.this)?.into(), I::StringIteratorProto)
                } else {
                    (e.object_of(a.this)?.into(), I::ArrayIteratorProto)
                };
                let class = Class::Iterator {
                    target,
                    kind,
                    next: 0,
                    executing: false,
                };
                Ok(e.heap.alloc_class(Some(e.intr_obj(proto)?), class)?.into())
            }
        })
    }

    /// Array and string iterators behave like branded generators. An
    /// abrupt end completes one, and a getter cannot resume it recursively.
    fn iterator_next(&mut self, h: &mut dyn Host, this: Value, string: bool) -> X<Value> {
        let Some(o) = this.object() else {
            return Err(self.type_error("Incompatible iterator receiver"));
        };
        let (target, kind, i) = match self.heap.class_mut(o)? {
            Class::Iterator {
                target,
                kind,
                next,
                executing,
            } if (*kind == Iteration::String) == string => {
                if *executing {
                    return Err(self.type_error("Iterator is already executing"));
                }
                *executing = true;
                (*target, *kind, *next)
            }
            _ => return Err(self.type_error("Incompatible iterator receiver")),
        };
        let result = self.iterator_item(h, target, kind, i);
        let Class::Iterator {
            target,
            next,
            executing,
            ..
        } = self.heap.class_mut(o)?
        else {
            return Err(fault());
        };
        *executing = false;
        let (value, done) = match result {
            Ok(Some((value, at))) => {
                *next = at;
                (value, false)
            }
            other => {
                *target = Value::UNDEFINED;
                other?;
                (Value::UNDEFINED, true)
            }
        };
        self.iterator_result(h, value, done)
    }

    pub(crate) fn iterator_result(
        &mut self,
        h: &mut dyn Host,
        value: Value,
        done: bool,
    ) -> X<Value> {
        self.tpush(value)?;
        let result = self
            .heap
            .alloc_object(Some(self.intr_obj(I::ObjectProto)?))?;
        self.tpush(result.into())?;
        self.define_data(h, result.into(), self.intr_key(I::Value)?, value)?;
        self.define_data(h, result.into(), self.intr_key(I::Done)?, Value::bool(done))?;
        Ok(result.into())
    }

    fn iterator_item(
        &mut self,
        h: &mut dyn Host,
        target: Value,
        kind: Iteration,
        i: u64,
    ) -> X<Option<(Value, u64)>> {
        if target.is_undefined() {
            return Ok(None);
        }
        self.charge(h, 1)?;
        if kind == Iteration::String {
            let s = target.string().ok_or_else(fault)?;
            let len = self.heap.string_len(s)?;
            let at = i as usize;
            if at >= len {
                return Ok(None);
            }
            let first = self.unit_at(s, at)?;
            if (0xd800..=0xdbff).contains(&first) && at + 1 < len {
                let second = self.unit_at(s, at + 1)?;
                if (0xdc00..=0xdfff).contains(&second) {
                    self.charge(h, 1)?;
                    return Ok(Some((self.text_value(&[first, second])?, i + 2)));
                }
            }
            return Ok(Some((self.text_value(&[first])?, i + 1)));
        }
        let len = if let Some(t) = self.typed(target)? {
            self.typed_length(t)? as u64
        } else {
            self.length_of(h, target)? as u64
        };
        if i >= len {
            return Ok(None);
        }
        let key = Value::number(i as f64);
        let value = if kind == Iteration::Keys {
            key
        } else {
            let value = self.read_item(h, target, i)?;
            if kind == Iteration::Entries {
                self.tpush(value)?;
                self.array_of(&[key, value])?.into()
            } else {
                value
            }
        };
        Ok(Some((value, i + 1)))
    }

    /// Object.fromEntries and Object.groupBy (§20.1.2). The groups
    /// are built directly on a private null-prototype object.
    fn collect_object(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let src = self.arg(a, 0)?;
        let f = self.arg(a, 1)?;
        let group = n == N::ObjectGroupBy;
        if src.is_null() || src.is_undefined() {
            return Err(self.type_error("Value is not iterable"));
        }
        if group && !self.callable(f)? {
            return Err(self.type_error("Group callback is not callable"));
        }
        let proto = if group {
            None
        } else {
            Some(self.intr_obj(I::ObjectProto)?)
        };
        let out = self.heap.alloc_object(proto)?;
        self.tpush(out.into())?;
        let method = self.iterator_method(h, src)?;
        self.tpush(method)?;
        self.consume_iterable(h, src, method, |e, h, value, i| {
            let (name, item) = if group {
                let k = e.call(h, f, Value::UNDEFINED, &[value, Value::number(i as f64)])?;
                e.tpush(k)?;
                (k, value)
            } else {
                if value.object().is_none() {
                    return Err(e.type_error("Iterator entry is not an object"));
                }
                let k = e.get(h, value, Key::Index(0))?;
                e.tpush(k)?;
                let v = e.get(h, value, Key::Index(1))?;
                e.tpush(v)?;
                (k, v)
            };
            let key = e.key_of(h, name, true)?;
            if let Key::Prop(p) = key {
                e.tpush(p.value())?;
            }
            if group {
                let arr = match e.own(out, key)? {
                    Own::Data(v, _) => v.object().ok_or_else(fault)?,
                    Own::None => {
                        let arr = e.new_array()?;
                        e.tpush(arr.into())?;
                        e.define_data(h, out.into(), key, arr.into())?;
                        arr
                    }
                    _ => return Err(fault()),
                };
                e.array_append(arr, item)?;
            } else {
                e.define_data(h, out.into(), key, item)?;
            }
            Ok(())
        })?;
        Ok(out.into())
    }
}
