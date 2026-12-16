//! Typed arrays (§23.2). Use the internal length, including when an own
//! length getter shadows the inherited accessor.
mod bytes;
use super::super::natives::{Args, Native as N};
use super::super::typed::{type_info, TYPES};
use super::{fault, Class, Engine, Host, ObjRef, Value, I, X};
use crate::heap::binary::{Element, Typed, View};

fn num(i: usize) -> Value {
    Value::number(i as f64)
}

impl Engine {
    pub(crate) fn typed_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.typed_method(h, n, a))
    }

    pub(super) fn typed_length(&mut self, t: Typed) -> X<usize> {
        Ok(self.view_length(t.view)? / t.element.width())
    }

    fn typed_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        use N::*;
        let x = self.arg(a, 0)?;
        let y = self.arg(a, 1)?;
        if matches!(
            n,
            Uint8FromHex
                | Uint8FromBase64
                | Uint8SetFromHex
                | Uint8SetFromBase64
                | Uint8ToHex
                | Uint8ToBase64
        ) {
            return self.byte_text(h, n, a);
        }
        if n == TypedArrayCtor {
            return Err(self.type_error("Abstract TypedArray constructor"));
        }
        if let Some(&(element, _, _, proto, _)) = TYPES.iter().find(|t| t.1 == n) {
            return self.typed_constructor(h, a, element, proto);
        }
        if matches!(n, TypedOf | TypedFrom) {
            if !self.constructor(h, a.this)? {
                return Err(self.type_error("Expected a constructor"));
            }
            if n == TypedFrom {
                if !y.is_undefined() && !self.callable(y)? {
                    return Err(self.type_error("Mapper is not callable"));
                }
                return self.typed_from(h, x, None, a);
            }
            let (out, t) = self.typed_result(h, a.this, a.argc as usize)?;
            for i in 0..a.argc {
                self.charge(h, 1)?;
                self.typed_set(h, t, i as usize, self.arg(a, i)?)?;
            }
            return Ok(out);
        }
        let o = a.this;
        let Some(t) = self.typed(o)? else {
            if n == TypedTag {
                return Ok(Value::UNDEFINED);
            }
            return Err(self.type_error("Expected a typed array"));
        };
        let v = t.view;
        let len = t.length(&self.heap)?;
        match n {
            TypedTag => return Ok(self.heap.intern_str(type_info(t.element)?.2)?.into()),
            TypedBuffer => return Ok(v.buffer.into()),
            TypedByteLength => return Ok(num(len.unwrap_or(0) * t.element.width())),
            TypedByteOffset => return Ok(num(len.map_or(0, |_| v.offset))),
            TypedLength => return Ok(num(len.unwrap_or(0))),
            TypedSubarray => return self.typed_subarray(h, a, t, len.unwrap_or(0)),
            _ => {}
        }
        if matches!(
            n,
            TypedSet | TypedFill | TypedCopyWithin | TypedSort | TypedReverse
        ) && self.heap.buffer(v.buffer)?.immutable
        {
            return Err(self.type_error("Immutable ArrayBuffer"));
        }
        if n == TypedSet {
            return self.typed_assign(h, t, x, y);
        }
        let len = self.typed_length(t)?;
        match n {
            TypedMap | TypedFilter => self.typed_transform(h, a, t, len, n == TypedFilter),
            TypedSlice => self.typed_slice(h, a, t, len),
            TypedFill | TypedCopyWithin => self.typed_move(h, a, t, len, n == TypedFill),
            TypedWith | TypedToReversed => {
                let replace = n == TypedWith;
                let (index, value) = if replace {
                    let r = self.integer_of(h, x)?;
                    let at = if r < 0.0 { len as f64 + r } else { r };
                    let item = self.element_value(h, t.element, y)?;
                    self.tpush(item)?;
                    if !(0.0..t.length(&self.heap)?.unwrap_or(0) as f64).contains(&at) {
                        return Err(self.buffer_range());
                    }
                    (at as usize, item)
                } else {
                    (usize::MAX, Value::UNDEFINED)
                };
                let out = self.typed_create_same(h, t, len)?;
                let dest = self.typed(out)?.ok_or_else(fault)?;
                for i in 0..len {
                    self.charge(h, 1)?;
                    let item = if i == index {
                        value
                    } else {
                        self.typed_get(t, if replace { i } else { len - 1 - i })?
                            .unwrap_or(Value::UNDEFINED)
                    };
                    self.typed_set(h, dest, i, item)?;
                }
                Ok(out)
            }
            TypedSort | TypedToSorted => {
                if !x.is_undefined() && !self.callable(x)? {
                    return Err(self.type_error("Comparator is not callable"));
                }
                self.array_sort(h, o, len as u64, x, n == TypedToSorted, true)
            }
            TypedEntries => self.iterator_builtin(h, ArrayEntries, a),
            TypedKeys => self.iterator_builtin(h, ArrayKeys, a),
            TypedValues => self.iterator_builtin(h, ArrayValues, a),
            TypedAt => self.array_elements(h, ArrayAt, a, o, len as u64),
            TypedIncludes => self.array_elements(h, ArrayIncludes, a, o, len as u64),
            TypedIndexOf => self.array_elements(h, ArrayIndexOf, a, o, len as u64),
            TypedLastIndexOf => self.array_elements(h, ArrayLastIndexOf, a, o, len as u64),
            TypedJoin | TypedToLocaleString => self.array_elements(h, n, a, o, len as u64),
            TypedReverse => self.array_elements(h, ArrayReverse, a, o, len as u64),
            TypedForEach => self.array_visit(h, ArrayForEach, a, o, len as u64, true),
            TypedFind => self.array_visit(h, ArrayFind, a, o, len as u64, true),
            TypedFindIndex => self.array_visit(h, ArrayFindIndex, a, o, len as u64, true),
            TypedFindLast => self.array_visit(h, ArrayFindLast, a, o, len as u64, true),
            TypedFindLastIndex => self.array_visit(h, ArrayFindLastIndex, a, o, len as u64, true),
            TypedReduce => self.array_visit(h, ArrayReduce, a, o, len as u64, true),
            TypedReduceRight => self.array_visit(h, ArrayReduceRight, a, o, len as u64, true),
            TypedSome => self.array_visit(h, ArraySome, a, o, len as u64, true),
            TypedEvery => self.array_visit(h, ArrayEvery, a, o, len as u64, true),
            _ => Err(fault()),
        }
    }

    fn typed_constructor(
        &mut self,
        h: &mut dyn Host,
        a: &Args,
        element: Element,
        default: I,
    ) -> X<Value> {
        if a.new_target.is_undefined() {
            return Err(self.type_error("Constructor requires new"));
        }
        let x = self.arg(a, 0)?;
        let Some(obj) = x.object() else {
            let size = self.buffer_index(h, x)?;
            let proto = self.proto_from_ctor(h, a.new_target, default)?;
            self.tpush(proto.into())?;
            return self.typed_alloc(h, element, proto, size);
        };
        let proto = self.proto_from_ctor(h, a.new_target, default)?;
        self.tpush(proto.into())?;
        match self.heap.class(obj)? {
            Class::ArrayBuffer(_) => {
                let width = element.width();
                let offset = self.buffer_index(h, self.arg(a, 1)?)?;
                if !offset.is_multiple_of(width) {
                    return Err(self.buffer_range());
                }
                let length = self.arg(a, 2)?;
                let size = if length.is_undefined() {
                    None
                } else {
                    Some(self.buffer_index(h, length)?)
                };
                let total = self.attached_length(obj)?;
                let Some(remaining) = total.checked_sub(offset) else {
                    return Err(self.buffer_range());
                };
                let bytes = match size {
                    Some(n) if n <= remaining / width => Some(n * width),
                    None if self.heap.buffer(obj)?.max.is_some() => None,
                    None if remaining.is_multiple_of(width) => Some(remaining),
                    _ => return Err(self.buffer_range()),
                };
                let view = View {
                    buffer: obj,
                    offset,
                    bytes,
                };
                self.wrap_typed(proto, Typed { view, element })
            }
            Class::TypedArray(t) => {
                let src = *t;
                let size = self.typed_length(src)?;
                self.match_content(src.element, element)?;
                let out = self.typed_alloc(h, element, proto, size)?;
                let dest = self.typed(out)?.ok_or_else(fault)?;
                self.copy_typed(h, src, dest, 0, size)?;
                Ok(out)
            }
            _ => self.typed_from(h, x, Some((element, proto)), a),
        }
    }

    fn wrap_typed(&mut self, proto: ObjRef, t: Typed) -> X<Value> {
        let out = self.heap.alloc_class(Some(proto), Class::TypedArray(t))?;
        self.tpush(out.into())?;
        Ok(out.into())
    }

    fn typed_alloc(
        &mut self,
        h: &mut dyn Host,
        element: Element,
        proto: ObjRef,
        len: usize,
    ) -> X<Value> {
        let size = len
            .checked_mul(element.width())
            .ok_or_else(|| self.buffer_range())?;
        let buffer = self.new_buffer(h, self.intr_obj(I::ArrayBufferProto)?, size, None, false)?;
        let view = View {
            buffer,
            offset: 0,
            bytes: Some(size),
        };
        self.wrap_typed(proto, Typed { view, element })
    }

    pub(super) fn typed_create_same(&mut self, h: &mut dyn Host, t: Typed, len: usize) -> X<Value> {
        self.typed_alloc(h, t.element, self.intr_obj(type_info(t.element)?.1)?, len)
    }

    fn typed_result(&mut self, h: &mut dyn Host, ctor: Value, len: usize) -> X<(Value, Typed)> {
        let out = self.invoke(h, ctor, Value::UNDEFINED, &[num(len)], true)?;
        self.tpush(out)?;
        let Some(t) = self.typed(out)? else {
            return Err(self.type_error("Expected typed array result"));
        };
        if self.typed_length(t)? < len || self.heap.buffer(t.view.buffer)?.immutable {
            return Err(self.type_error("Invalid typed array result"));
        }
        Ok((out, t))
    }

    fn match_content(&mut self, a: Element, b: Element) -> X<()> {
        if a.is_big() != b.is_big() {
            return Err(self.type_error("Incompatible typed array content types"));
        }
        Ok(())
    }

    fn typed_species(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        t: Typed,
        len: usize,
    ) -> X<(Value, Typed)> {
        let c = self.species_constructor(h, o, type_info(t.element)?.0)?;
        let (out, dest) = self.typed_result(h, c, len)?;
        self.match_content(t.element, dest.element)?;
        Ok((out, dest))
    }

    // Iterable input is exhausted before construction or conversion.
    // Array-like input instead reads each value just before converting it.
    fn typed_from(
        &mut self,
        h: &mut dyn Host,
        x: Value,
        kind: Option<(Element, ObjRef)>,
        a: &Args,
    ) -> X<Value> {
        let (base, len, source) =
            if let Some(method) = self.get_method(h, x, self.sym_key(I::SymIterator)?)? {
                self.tpush(method)?;
                let (it, next) = self.iterator_record(h, x, method)?;
                let base = self.heap.registers_len();
                while let Some(value) = self.iterator_step(h, it, next, true)? {
                    self.tpush(value)?;
                }
                (Some(base), (self.heap.registers_len() - base) as usize, x)
            } else {
                let obj = self.object_of(x)?;
                self.tpush(obj.into())?;
                (None, self.length_of(h, obj.into())? as usize, obj.into())
            };
        let (out, t) = if let Some((element, proto)) = kind {
            let out = self.typed_alloc(h, element, proto, len)?;
            (out, self.typed(out)?.ok_or_else(fault)?)
        } else {
            self.typed_result(h, a.this, len)?
        };
        let mapper = self.arg(a, 1)?;
        for i in 0..len {
            self.charge(h, 1)?;
            self.rooted(|e| {
                let mut v = if let Some(base) = base {
                    e.abs(base + i as u32)?
                } else {
                    e.read_item(h, source, i as u64)?
                };
                e.tpush(v)?;
                if kind.is_none() && !mapper.is_undefined() {
                    v = e.call(h, mapper, e.arg(a, 2)?, &[v, num(i)])?;
                    e.tpush(v)?;
                }
                e.typed_set(h, t, i, v)
            })?;
        }
        Ok(out)
    }

    fn typed_assign(&mut self, h: &mut dyn Host, t: Typed, x: Value, y: Value) -> X<Value> {
        let offset = self.integer_of(h, y)?;
        if offset < 0.0 {
            return Err(self.buffer_range());
        }
        let offset = offset as usize;
        let len = self.typed_length(t)?;
        if let Some(src) = self.typed(x)? {
            let size = self.typed_length(src)?;
            if offset.saturating_add(size) > len {
                return Err(self.buffer_range());
            }
            self.copy_typed(h, src, t, offset, size)?;
        } else {
            let src = self.object_of(x)?;
            self.tpush(src.into())?;
            let size = self.length_of(h, src.into())? as usize;
            if offset.saturating_add(size) > len {
                return Err(self.buffer_range());
            }
            for i in 0..size {
                self.rooted(|e| {
                    let v = e.read_item(h, src.into(), i as u64)?;
                    e.tpush(v)?;
                    e.typed_set(h, t, offset + i, v)
                })?;
            }
        }
        Ok(Value::UNDEFINED)
    }

    fn copy_typed(
        &mut self,
        h: &mut dyn Host,
        src: Typed,
        dest: Typed,
        offset: usize,
        len: usize,
    ) -> X<()> {
        self.match_content(src.element, dest.element)?;
        if src.element == dest.element || src.element.is_big() {
            return self.copy_bytes(
                h,
                src.view.buffer,
                src.view.offset,
                dest.view.buffer,
                dest.position(offset)?,
                len * src.element.width(),
            );
        }
        // Converting between overlapping views needs the original values.
        let base = self.heap.registers_len();
        let snapshot = src.view.buffer == dest.view.buffer;
        if snapshot {
            for i in 0..len {
                self.charge(h, 1)?;
                let value = self.typed_get(src, i)?.ok_or_else(fault)?;
                self.tpush(value)?;
            }
        }
        for i in 0..len {
            self.charge(h, 1)?;
            let value = if snapshot {
                self.abs(base + i as u32)?
            } else {
                self.typed_get(src, i)?.ok_or_else(fault)?
            };
            self.typed_set(h, dest, offset + i, value)?;
        }
        Ok(())
    }

    fn typed_subarray(&mut self, h: &mut dyn Host, a: &Args, t: Typed, len: usize) -> X<Value> {
        let begin = self.typed_relative(h, self.arg(a, 0)?, len)?;
        let end = self.arg(a, 1)?;
        let offset = t.position(begin)?;
        let mut args = [t.view.buffer.into(), num(offset), Value::UNDEFINED];
        let n = if t.view.bytes.is_none() && end.is_undefined() {
            2
        } else {
            let end = if end.is_undefined() {
                len
            } else {
                self.typed_relative(h, end, len)?
            };
            if let Some(last) = args.last_mut() {
                *last = num(end.saturating_sub(begin))
            }
            3
        };
        let c = self.species_constructor(h, a.this, type_info(t.element)?.0)?;
        let out = self.invoke(
            h,
            c,
            Value::UNDEFINED,
            args.get(..n).ok_or_else(fault)?,
            true,
        )?;
        self.tpush(out)?;
        let Some(dest) = self.typed(out)? else {
            return Err(self.type_error("Expected typed array result"));
        };
        self.typed_length(dest)?;
        self.match_content(t.element, dest.element)?;
        Ok(out)
    }

    fn typed_relative(&mut self, h: &mut dyn Host, x: Value, len: usize) -> X<usize> {
        Ok(super::array::relative(self.integer_of(h, x)?, len as u64) as usize)
    }

    fn typed_slice(&mut self, h: &mut dyn Host, a: &Args, t: Typed, len: usize) -> X<Value> {
        let start = self.typed_relative(h, self.arg(a, 0)?, len)?;
        let end = self.arg(a, 1)?;
        let end = if end.is_undefined() {
            len
        } else {
            self.typed_relative(h, end, len)?
        };
        let count = end.saturating_sub(start);
        let (out, dest) = self.typed_species(h, a.this, t, count)?;
        if count > 0 {
            let n = count.min(self.typed_length(t)?.saturating_sub(start));
            if dest.element == t.element || t.element.is_big() {
                // A species constructor can return an overlapping view.
                // Slice copies forwards, even across the overlap.
                let size = n * t.element.width();
                let src = t.position(start)?;
                if t.view.buffer == dest.view.buffer {
                    for i in 0..size {
                        self.charge(h, 1)?;
                        let bytes = self
                            .heap
                            .buffer_mut(t.view.buffer)?
                            .bytes
                            .as_mut()
                            .ok_or_else(fault)?;
                        let byte = *bytes.get(src + i).ok_or_else(fault)?;
                        *bytes.get_mut(dest.view.offset + i).ok_or_else(fault)? = byte;
                    }
                } else {
                    self.copy_bytes(
                        h,
                        t.view.buffer,
                        src,
                        dest.view.buffer,
                        dest.view.offset,
                        size,
                    )?;
                }
            } else {
                for i in 0..n {
                    self.charge(h, 1)?;
                    let value = self.typed_get(t, start + i)?.ok_or_else(fault)?;
                    self.typed_set(h, dest, i, value)?;
                }
            }
        }
        Ok(out)
    }

    fn typed_transform(
        &mut self,
        h: &mut dyn Host,
        a: &Args,
        t: Typed,
        len: usize,
        filter: bool,
    ) -> X<Value> {
        let f = self.arg(a, 0)?;
        if !self.callable(f)? {
            return Err(self.type_error("Expected a callback"));
        }
        let this = self.arg(a, 1)?;
        let map = if filter {
            None
        } else {
            Some(self.typed_species(h, a.this, t, len)?)
        };
        let base = self.heap.registers_len();
        for i in 0..len {
            self.charge(h, 1)?;
            let v = self.typed_get(t, i)?.unwrap_or(Value::UNDEFINED);
            // A BigInt read allocates a value independent of the backing bytes.
            let mark = self.tpush(v)?;
            let result = self.call(h, f, this, &[v, num(i), a.this])?;
            if let Some((_, dest)) = map {
                self.tpush(result)?;
                self.typed_set(h, dest, i, result)?;
            } else if self.truthy(result)? {
                continue;
            }
            self.trunc(mark);
        }
        if let Some((out, _)) = map {
            return Ok(out);
        }
        let kept = self.heap.registers_len() - base;
        let (out, dest) = self.typed_species(h, a.this, t, kept as usize)?;
        for i in 0..kept {
            self.charge(h, 1)?;
            self.typed_set(h, dest, i as usize, self.abs(base + i)?)?;
        }
        Ok(out)
    }

    fn typed_move(
        &mut self,
        h: &mut dyn Host,
        a: &Args,
        t: Typed,
        len: usize,
        fill: bool,
    ) -> X<Value> {
        let x = self.arg(a, 0)?;
        let mut value = Value::UNDEFINED;
        let to = if fill {
            value = self.element_value(h, t.element, x)?;
            self.tpush(value)?;
            0
        } else {
            self.typed_relative(h, x, len)?
        };
        let start = self.typed_relative(h, self.arg(a, 1)?, len)?;
        let end = self.arg(a, 2)?;
        let end = if end.is_undefined() {
            len
        } else {
            self.typed_relative(h, end, len)?
        };
        if fill {
            let current = self.typed_length(t)?;
            for i in start..end.min(current) {
                self.charge(h, 1)?;
                self.typed_set(h, t, i, value)?;
            }
        } else if end > start && len > to {
            let current = self.typed_length(t)?;
            let count = end
                .min(current)
                .saturating_sub(start)
                .min(current.min(len).saturating_sub(to));
            self.copy_bytes(
                h,
                t.view.buffer,
                t.position(start)?,
                t.view.buffer,
                t.position(to)?,
                count * t.element.width(),
            )?;
        }
        Ok(a.this)
    }
}
