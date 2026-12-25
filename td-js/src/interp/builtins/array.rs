//! Array exotic objects and generic array-like methods (§23.1).
mod from_async;
use super::super::natives::{Args, Native as N};
use super::super::props::Key;
use super::super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use crate::heap::{object::Class, PropertyKey};
use crate::value::Value;
use crate::ObjRef;
use td_alloc::BudgetVec;

const MAX: u64 = (1 << 53) - 1;
/// Elements a dense array moves for one unit of fuel, read twice for a
/// hole and moved once in place.
const MOVED_AT_ONCE: u64 = 16;
fn number(i: u64) -> Value {
    Value::number(i as f64)
}
pub(super) fn relative(v: f64, len: u64) -> u64 {
    if v < 0.0 {
        len.saturating_sub((-v) as u64)
    } else {
        (v as u64).min(len)
    }
}

impl Engine {
    // An array-like can have ordinary keys all the way up to 2^53-2.
    pub(super) fn position(&mut self, i: u64) -> X<Key> {
        if i < u32::MAX as u64 {
            Ok(Key::Index(i as u32))
        } else {
            Ok(Key::Prop(PropertyKey::String(self.number_atom(i as f64)?)))
        }
    }
    // Missing large indices need no atom unless a proxy can observe
    // the key. Deletion only consults the receiver.
    fn existing_position(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        i: u64,
        inherited: bool,
    ) -> X<Option<Key>> {
        if i < u32::MAX as u64 {
            return Ok(Some(Key::Index(i as u32)));
        }
        use super::super::numconv::{number_to_text, NUMBER_TEXT};
        let mut buf = [0; NUMBER_TEXT];
        let n = number_to_text(i as f64, &mut buf);
        if let Some(s) = self
            .heap
            .lookup_atom(crate::StrView::Latin1(buf.get(..n).ok_or_else(fault)?))
        {
            return Ok(Some(Key::Prop(PropertyKey::String(s))));
        }
        let mut at = o.object();
        while let Some(obj) = at {
            self.charge(h, 1)?;
            if self.is_proxy(obj)? {
                return Ok(Some(self.position(i)?));
            }
            if !inherited {
                break;
            }
            at = self.heap.proto(obj)?;
        }
        Ok(None)
    }

    fn read_at(&mut self, h: &mut dyn Host, o: Value, i: u64, skip: bool) -> X<Option<Value>> {
        self.charge(h, 1)?;
        self.rooted(|e| {
            let Some(k) = e.existing_position(h, o, i, true)? else {
                return Ok(if skip { None } else { Some(Value::UNDEFINED) });
            };
            if let Key::Prop(p) = k {
                e.tpush(p.value())?;
            }
            if skip && !e.has(h, o.object().ok_or_else(fault)?, k)? {
                return Ok(None);
            }
            Ok(Some(e.get(h, o, k)?))
        })
    }
    pub(crate) fn read_item(&mut self, h: &mut dyn Host, o: Value, i: u64) -> X<Value> {
        self.read_at(h, o, i, false)?.ok_or_else(fault)
    }
    fn write_at(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        i: u64,
        v: Option<Value>,
        create: bool,
    ) -> X<()> {
        self.charge(h, 1)?;
        self.rooted(|e| {
            if let Some(v) = v {
                e.tpush(v)?;
            }
            let key = if v.is_none() {
                let Some(k) = e.existing_position(h, o, i, false)? else {
                    return Ok(());
                };
                k
            } else {
                e.position(i)?
            };
            if let Key::Prop(p) = key {
                e.tpush(p.value())?;
            }
            match v {
                None => {
                    e.delete(h, o, key, true)?;
                }
                Some(x) if create => {
                    if !e.define_data(h, o, key, x)? {
                        return Err(e.redefine_error(key));
                    }
                }
                Some(x) => e.set(h, o, key, x, true)?,
            }
            Ok(())
        })
    }
    fn write_length(&mut self, h: &mut dyn Host, o: Value, n: u64) -> X<()> {
        self.set(h, o, self.intr_key(I::Length)?, number(n), true)
    }
    fn check_length(&mut self, n: u64) -> X<u64> {
        if n > MAX {
            Err(self.type_error("Invalid array-like length"))
        } else {
            Ok(n)
        }
    }
    fn sized_array(&mut self, h: &mut dyn Host, n: u64) -> X<Value> {
        if n > u32::MAX as u64 {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid array length")]));
        }
        let arr = self.new_array()?;
        self.tpush(arr.into())?;
        self.set_length_to(h, arr, n as u32)?;
        Ok(arr.into())
    }
    pub(crate) fn constructor(&mut self, h: &mut dyn Host, mut v: Value) -> X<bool> {
        for _ in 0..=self.heap.counts().objects {
            self.charge(h, 1)?;
            let Some(o) = v.object() else {
                return Ok(false);
            };
            match self.heap.class(o)? {
                Class::Native(id) => return Ok(super::super::natives::is_constructor(*id)),
                Class::Closure { code: Some(c), .. } => {
                    return Ok(
                        matches!(self.heap.class(*c)?,Class::Code(c) if c.kind.constructor()),
                    )
                }
                Class::Proxy { constructible, .. } => return Ok(*constructible),
                Class::Bound { target, .. } => v = *target,
                _ => return Ok(false),
            }
        }
        Err(fault())
    }
    /// ArraySpeciesCreate (§10.4.2.3). The result stays on the root stack.
    fn species(&mut self, h: &mut dyn Host, o: Value, len: u64) -> X<Value> {
        if self.is_array(h, o)? {
            let mut c = self.get(h, o, self.intr_key(I::Constructor)?)?;
            if c.object().is_some() {
                self.tpush(c)?;
                c = self.get(h, c, self.sym_key(I::SymSpecies)?)?;
                if c.is_null() {
                    c = Value::UNDEFINED
                }
            }
            if !c.is_undefined() {
                if !self.constructor(h, c)? {
                    return Err(self.type_error("Array species is not a constructor"));
                }
                let v = self.invoke(h, c, Value::UNDEFINED, &[number(len)], true)?;
                self.tpush(v)?;
                return Ok(v);
            }
        }
        self.sized_array(h, len)
    }
    pub(crate) fn array_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        self.rooted(|e| e.array_method(h, n, a))
    }
    fn array_method(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        use N::*;
        let x = self.arg(a, 0)?;
        let y = self.arg(a, 1)?;
        if n == ArrayFromAsync {
            return self.array_from_async(h, a);
        }
        if n == ArraySpecies {
            return Ok(a.this);
        }
        if n == ArrayIsArray {
            return Ok(Value::bool(self.is_array(h, x)?));
        }
        if n == ArrayCtor || n == ArrayOf {
            let len = u64::from(a.argc);
            let out = if n == ArrayOf && self.constructor(h, a.this)? {
                self.invoke(h, a.this, Value::UNDEFINED, &[number(len)], true)?
            } else {
                let p = self.proto_from_ctor(h, a.new_target, I::ArrayProto)?;
                self.tpush(p.into())?;
                let arr = self.new_array()?;
                self.heap.set_proto(arr, Some(p))?;
                arr.into()
            };
            self.tpush(out)?;
            if n == ArrayCtor && len == 1 && x.as_number().is_some() {
                let size = self.array_length_of(h, x)?;
                self.write_length(h, out, size.into())?;
                return Ok(out);
            }
            for i in 0..a.argc {
                self.write_at(h, out, i.into(), Some(self.arg(a, i)?), true)?;
            }
            if n == ArrayOf {
                self.write_length(h, out, len)?;
            }
            return Ok(out);
        }
        if n == ArrayFrom && !y.is_undefined() && !self.callable(y)? {
            return Err(self.type_error("Array.from mapper is not callable"));
        }
        if n == ArrayFrom {
            if let Some(method) = self.get_method(h, x, self.sym_key(I::SymIterator)?)? {
                self.tpush(method)?;
                let out = if self.constructor(h, a.this)? {
                    self.invoke(h, a.this, Value::UNDEFINED, &[], true)?
                } else {
                    self.new_array()?.into()
                };
                self.tpush(out)?;
                let len = self.consume_iterable(h, x, method, |e, h, v, i| {
                    let value = if y.is_undefined() {
                        v
                    } else {
                        e.call(h, y, e.arg(a, 2)?, &[v, number(i)])?
                    };
                    e.write_at(h, out, i, Some(value), true)
                })?;
                self.write_length(h, out, len)?;
                return Ok(out);
            }
        }
        if matches!(n, ArraySort | ArrayToSorted) && !x.is_undefined() && !self.callable(x)? {
            return Err(self.type_error("Comparator must be a function or undefined"));
        }
        let obj = self.object_of(if n == ArrayFrom { x } else { a.this })?;
        let o = Value::from(obj);
        self.tpush(o)?;
        if n == ArrayConcat {
            return self.array_concat(h, a, o);
        }
        let len = self.length_of(h, o)? as u64;
        self.array_elements(h, n, a, o, len)
    }

    pub(super) fn array_elements(
        &mut self,
        h: &mut dyn Host,
        n: N,
        a: &Args,
        o: Value,
        len: u64,
    ) -> X<Value> {
        use N::*;
        let x = self.arg(a, 0)?;
        let y = self.arg(a, 1)?;
        match n {
            ArrayAt | ArrayWith => {
                let r = self.integer_of(h, x)?;
                let k = if r < 0.0 { len as f64 + r } else { r };
                if k < 0.0 || k >= len as f64 {
                    if n == ArrayAt {
                        return Ok(Value::UNDEFINED);
                    }
                    return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid index")]));
                }
                let k = k as u64;
                if n == ArrayAt {
                    return self.read_item(h, o, k);
                }
                let out = self.sized_array(h, len)?;
                for i in 0..len {
                    let v = if i == k { y } else { self.read_item(h, o, i)? };
                    self.write_at(h, out, i, Some(v), true)?;
                }
                Ok(out)
            }
            ArrayFrom => {
                let out = if self.constructor(h, a.this)? {
                    let v = self.invoke(h, a.this, Value::UNDEFINED, &[number(len)], true)?;
                    self.tpush(v)?;
                    v
                } else {
                    self.sized_array(h, len)?
                };
                for i in 0..len {
                    let v = self.read_item(h, o, i)?;
                    let v = if y.is_undefined() {
                        v
                    } else {
                        self.call(h, y, self.arg(a, 2)?, &[v, number(i)])?
                    };
                    self.write_at(h, out, i, Some(v), true)?;
                }
                self.write_length(h, out, len)?;
                Ok(out)
            }
            ArrayJoin | ArrayToLocaleString | TypedJoin | TypedToLocaleString => {
                let sep = if matches!(n, ArrayJoin | TypedJoin) && !x.is_undefined() {
                    self.string_of(h, x)?
                } else {
                    self.heap.intern_str(",")?
                };
                self.tpush(sep.into())?;
                // Typed elements cannot form cycles.
                if matches!(n, TypedJoin | TypedToLocaleString) {
                    return self.join_items(h, o, len, sep, n == TypedToLocaleString);
                }
                if self.joining.contains(&o) {
                    return self.intr(I::Empty);
                }
                let slot = self.native_depth as usize;
                *self.joining.get_mut(slot).ok_or_else(fault)? = o;
                let result = self.join_items(h, o, len, sep, n == ArrayToLocaleString);
                *self.joining.get_mut(slot).ok_or_else(fault)? = Value::UNDEFINED;
                result
            }
            ArrayIndexOf | ArrayLastIndexOf | ArrayIncludes => {
                let miss = if n == ArrayIncludes {
                    Value::FALSE
                } else {
                    Value::int(-1)
                };
                if len == 0 {
                    return Ok(miss);
                }
                let back = n == ArrayLastIndexOf;
                let from = if back && a.argc < 2 {
                    len as f64 - 1.0
                } else {
                    self.integer_of(h, y)?
                };
                if back && from < -(len as f64) {
                    return Ok(miss);
                }
                let start = relative(from, len);
                for step in 0..if back {
                    start.min(len - 1) + 1
                } else {
                    len - start
                } {
                    let i = if back {
                        start.min(len - 1) - step
                    } else {
                        start + step
                    };
                    if let Some(v) = self.read_at(h, o, i, n != ArrayIncludes)? {
                        let equal = self.rooted(|e| {
                            e.tpush(v)?;
                            e.strict_equals(v, x)
                        })?;
                        if equal || n == ArrayIncludes && x == Value::NAN && v == Value::NAN {
                            return Ok(if n == ArrayIncludes {
                                Value::TRUE
                            } else {
                                number(i)
                            });
                        }
                    }
                }
                Ok(miss)
            }
            ArrayEvery | ArraySome | ArrayFilter | ArrayMap | ArrayForEach | ArrayFind
            | ArrayFindLast | ArrayFindIndex | ArrayFindLastIndex | ArrayReduce
            | ArrayReduceRight => self.array_visit(h, n, a, o, len, false),
            ArraySlice => {
                let start = relative(self.integer_of(h, x)?, len);
                let end = if y.is_undefined() {
                    len
                } else {
                    relative(self.integer_of(h, y)?, len)
                };
                let count = end.saturating_sub(start);
                let out = self.species(h, o, count)?;
                for i in 0..count {
                    if let Some(v) = self.read_at(h, o, start + i, true)? {
                        self.write_at(h, out, i, Some(v), true)?;
                    }
                }
                self.write_length(h, out, count)?;
                Ok(out)
            }
            ArrayReverse | ArrayToReversed => {
                if n == ArrayToReversed {
                    let out = self.sized_array(h, len)?;
                    for i in 0..len {
                        let v = self.read_item(h, o, len - 1 - i)?;
                        self.write_at(h, out, i, Some(v), true)?;
                    }
                    return Ok(out);
                }
                for i in 0..len / 2 {
                    let j = len - 1 - i;
                    self.rooted(|e| {
                        let lo = e.read_at(h, o, i, true)?;
                        if let Some(v) = lo {
                            e.tpush(v)?;
                        }
                        let hi = e.read_at(h, o, j, true)?;
                        if let Some(v) = hi {
                            e.tpush(v)?;
                        }
                        if lo.is_some() || hi.is_some() {
                            e.write_at(h, o, i, hi, false)?;
                            e.write_at(h, o, j, lo, false)?;
                        }
                        Ok(())
                    })?;
                }
                Ok(o)
            }
            ArrayFill | ArrayCopyWithin => {
                let z = self.arg(a, 2)?;
                let mut dest = 0;
                if n == ArrayCopyWithin {
                    dest = relative(self.integer_of(h, x)?, len)
                }
                let start = relative(self.integer_of(h, y)?, len);
                let end = if z.is_undefined() {
                    len
                } else {
                    relative(self.integer_of(h, z)?, len)
                };
                if n == ArrayFill {
                    for i in start..end {
                        self.write_at(h, o, i, Some(x), false)?;
                    }
                } else {
                    let count = (len - dest).min(end.saturating_sub(start));
                    self.move_items(
                        h,
                        o,
                        start,
                        dest,
                        count,
                        dest > start && dest < start + count,
                    )?;
                }
                Ok(o)
            }
            ArrayPop | ArrayShift => {
                if len == 0 {
                    self.write_length(h, o, 0)?;
                    return Ok(Value::UNDEFINED);
                }
                let v = self.read_item(h, o, if n == ArrayPop { len - 1 } else { 0 })?;
                self.tpush(v)?;
                if n == ArrayShift {
                    self.move_items(h, o, 1, 0, len - 1, false)?;
                }
                self.write_at(h, o, len - 1, None, false)?;
                self.write_length(h, o, len - 1)?;
                Ok(v)
            }
            ArrayPush | ArrayUnshift => {
                let count = u64::from(a.argc);
                let size = self.check_length(len + count)?;
                if n == ArrayUnshift && count != 0 {
                    self.move_items(h, o, 0, count, len, true)?;
                }
                let start = if n == ArrayPush { len } else { 0 };
                for i in 0..a.argc {
                    self.write_at(h, o, start + u64::from(i), Some(self.arg(a, i)?), false)?;
                }
                self.write_length(h, o, size)?;
                Ok(number(size))
            }
            ArraySplice | ArrayToSpliced => self.array_splice(h, a, o, len, n == ArrayToSpliced),
            ArraySort | ArrayToSorted => self.array_sort(h, o, len, x, n == ArrayToSorted, false),
            ArrayFlat | ArrayFlatMap => self.array_flat(h, a, o, len, n == ArrayFlatMap),
            _ => Err(fault()),
        }
    }
    /// Moves `count` elements from `src` to `dest`, at once where they lie
    /// in a dense array (`move_dense`), else each through the object.
    fn move_items(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        src: u64,
        dest: u64,
        count: u64,
        back: bool,
    ) -> X<()> {
        if count == 0 || self.move_dense(h, o, src, dest, count)? {
            return Ok(());
        }
        for k in 0..count {
            let d = if back { count - 1 - k } else { k };
            let v = self.read_at(h, o, src + d, true)?;
            self.write_at(h, o, dest + d, v, false)?;
        }
        Ok(())
    }
    /// `move_items` in an array's own storage; false, and nothing done,
    /// unless that shows no difference. So the elements moved and those
    /// they replace are dense and none a hole, which a prototype would
    /// answer for, `length` may change, and a move past the end finds the
    /// array extensible and no prototype with an index there.
    fn move_dense(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        src: u64,
        dest: u64,
        count: u64,
    ) -> X<bool> {
        let Some(arr) = o.object() else {
            return Ok(false);
        };
        let Class::Array { elements, length } = self.heap.class(arr)? else {
            return Ok(false);
        };
        let len = elements.len() as u64;
        let (from, end) = (src.saturating_add(count), dest.saturating_add(count));
        if u64::from(*length) != len
            || from > len
            || dest > len
            || end >= u64::from(u32::MAX)
            || self.heap.has_fixed_length(arr)?
            || (end > len
                && !(self.heap.is_extensible(arr)? && self.inherits_no_index(h, arr, len..end)?))
        {
            return Ok(false);
        }
        let units = count / MOVED_AT_ONCE + 1;
        self.charge(h, u32::try_from(units).unwrap_or(u32::MAX))?;
        let Class::Array { elements, .. } = self.heap.class(arr)? else {
            return Err(fault());
        };
        let (src, from, dest) = (src as usize, from as usize, dest as usize);
        let kept = end.min(len) as usize;
        for range in [src..from, dest..kept] {
            if elements
                .get(range)
                .ok_or_else(fault)?
                .contains(&Value::HOLE)
            {
                return Ok(false);
            }
        }
        let more = end.saturating_sub(len) as usize;
        if more > 0 {
            self.heap.reserve_elements(arr, more)?;
        }
        let Class::Array { elements, length } = self.heap.class_mut(arr)? else {
            return Err(fault());
        };
        for _ in 0..more {
            elements
                .push_within_capacity(Value::HOLE)
                .map_err(|_| fault())?;
        }
        *length = elements.len() as u32;
        elements.copy_within(src..from, dest);
        Ok(true)
    }
    /// Whether no prototype of `arr` has a property at one of `indices` or
    /// answers for its own.
    fn inherits_no_index(
        &mut self,
        h: &mut dyn Host,
        arr: ObjRef,
        indices: core::ops::Range<u64>,
    ) -> X<bool> {
        let mut at = self.heap.proto(arr)?;
        while let Some(p) = at {
            match self.heap.class(p)? {
                Class::Ordinary => {}
                Class::Array { elements, .. } if elements.is_empty() => {}
                _ => return Ok(false),
            }
            let count = indices.end.saturating_sub(indices.start);
            self.charge(h, u32::try_from(count).unwrap_or(u32::MAX))?;
            for i in indices.clone() {
                let Some(key) = self.index_atom(i as u32, false)? else {
                    continue;
                };
                if self.heap.get_own(p, PropertyKey::String(key))?.is_some() {
                    return Ok(false);
                }
            }
            at = self.heap.proto(p)?;
        }
        Ok(true)
    }
    fn array_splice(
        &mut self,
        h: &mut dyn Host,
        a: &Args,
        o: Value,
        len: u64,
        copy: bool,
    ) -> X<Value> {
        let start = relative(self.integer_of(h, self.arg(a, 0)?)?, len);
        let remove = match a.argc {
            0 => 0,
            1 => len - start,
            _ => (self.integer_of(h, self.arg(a, 1)?)? as u64).min(len - start),
        };
        let insert = u64::from(a.argc.saturating_sub(2));
        let size = self.check_length(len - remove + insert)?;
        let out = if copy {
            self.sized_array(h, size)?
        } else {
            self.species(h, o, remove)?
        };
        if copy {
            for i in 0..start {
                let v = self.read_item(h, o, i)?;
                self.write_at(h, out, i, Some(v), true)?;
            }
        } else {
            for i in 0..remove {
                if let Some(v) = self.read_at(h, o, start + i, true)? {
                    self.write_at(h, out, i, Some(v), true)?;
                }
            }
            self.write_length(h, out, remove)?;
            if insert != remove {
                self.move_items(
                    h,
                    o,
                    start + remove,
                    start + insert,
                    len - start - remove,
                    insert > remove,
                )?;
                for i in (size..len).rev() {
                    self.write_at(h, o, i, None, false)?;
                }
            }
        }
        for i in 2..a.argc {
            self.write_at(
                h,
                if copy { out } else { o },
                start + u64::from(i - 2),
                Some(self.arg(a, i)?),
                copy,
            )?;
        }
        if copy {
            for i in start + remove..len {
                let v = self.read_item(h, o, i)?;
                self.write_at(h, out, i - remove + insert, Some(v), true)?;
            }
        } else {
            self.write_length(h, o, size)?;
        }
        Ok(out)
    }

    pub(super) fn array_visit(
        &mut self,
        h: &mut dyn Host,
        n: N,
        a: &Args,
        o: Value,
        len: u64,
        typed: bool,
    ) -> X<Value> {
        use N::*;
        let cb = self.arg(a, 0)?;
        if !self.callable(cb)? {
            return Err(self.type_error("Array callback is not a function"));
        }
        let back = matches!(n, ArrayReduceRight | ArrayFindLast | ArrayFindLastIndex);
        let reduce = matches!(n, ArrayReduce | ArrayReduceRight);
        let find = matches!(
            n,
            ArrayFind | ArrayFindLast | ArrayFindIndex | ArrayFindLastIndex
        );
        let this = self.arg(a, 1)?;
        let mut have = a.argc > 1;
        let mut acc = this;
        let at = self.tpush(acc)?;
        let out = match n {
            ArrayMap => self.species(h, o, len)?,
            ArrayFilter => self.species(h, o, 0)?,
            ArrayEvery => Value::TRUE,
            ArraySome => Value::FALSE,
            ArrayFindIndex | ArrayFindLastIndex => Value::int(-1),
            _ => Value::UNDEFINED,
        };
        let mut to = 0;
        let mark = self.heap.registers_len();
        for step in 0..len {
            let i = if back { len - step - 1 } else { step };
            let Some(v) = self.read_at(h, o, i, !find && !typed)? else {
                continue;
            };
            self.tpush(v)?;
            if reduce {
                acc = if have {
                    self.call(h, cb, Value::UNDEFINED, &[acc, v, number(i), o])?
                } else {
                    v
                };
                self.set_abs(at, acc)?;
                have = true;
            } else {
                let result = self.call(h, cb, this, &[v, number(i), o])?;
                let yes = self.truthy(result)?;
                match n {
                    ArrayFilter if yes => {
                        self.write_at(h, out, to, Some(v), true)?;
                        to += 1;
                    }
                    ArrayMap => self.write_at(h, out, i, Some(result), true)?,
                    ArrayEvery if !yes => return Ok(Value::FALSE),
                    ArraySome if yes => return Ok(Value::TRUE),
                    ArrayFind | ArrayFindLast if yes => return Ok(v),
                    ArrayFindIndex | ArrayFindLastIndex if yes => return Ok(number(i)),
                    _ => {}
                }
            }
            self.trunc(mark);
        }
        if reduce && !have {
            return Err(self.type_error("Reduce of empty array with no initial value"));
        }
        Ok(if reduce { acc } else { out })
    }
    fn array_concat(&mut self, h: &mut dyn Host, a: &Args, o: Value) -> X<Value> {
        let out = self.species(h, o, 0)?;
        let mut to = 0;
        for i in 0..=a.argc {
            self.charge(h, 1)?;
            let v = if i == 0 { o } else { self.arg(a, i - 1)? };
            let spread = if v.object().is_none() {
                false
            } else {
                let s = self.get(h, v, self.sym_key(I::SymIsConcatSpreadable)?)?;
                if s.is_undefined() {
                    self.is_array(h, v)?
                } else {
                    self.truthy(s)?
                }
            };
            if spread {
                let n = self.length_of(h, v)? as u64;
                self.check_length(to + n)?;
                for j in 0..n {
                    if let Some(x) = self.read_at(h, v, j, true)? {
                        self.write_at(h, out, to, Some(x), true)?;
                    }
                    to += 1;
                }
            } else {
                self.check_length(to + 1)?;
                self.write_at(h, out, to, Some(v), true)?;
                to += 1;
            }
        }
        self.write_length(h, out, to)?;
        Ok(out)
    }
    fn array_flat(
        &mut self,
        h: &mut dyn Host,
        a: &Args,
        o: Value,
        len: u64,
        map: bool,
    ) -> X<Value> {
        let x = self.arg(a, 0)?;
        if map && !self.callable(x)? {
            return Err(self.type_error("Array mapper is not callable"));
        }
        let depth = if map || x.is_undefined() {
            1
        } else {
            self.integer_of(h, x)? as u64
        };
        let out = self.species(h, o, 0)?;
        // Pending arrays occupy one rooted register each, including a
        // mapper's result and arrays detached by indexed accessors.
        let mut stack = BudgetVec::new(&self.heap.budget).map_err(crate::Termination::from)?;
        let mut to = 0;
        let root = self.tpush(o)?;
        self.heap
            .retry(|_| Ok(stack.try_push((root, len, 0u64, depth))?))?;
        while let Some((slot, length, i, left)) = stack.last_mut() {
            let (slot, length, left) = (*slot, *length, *left);
            if *i >= length {
                stack.pop();
                self.trunc(slot);
                continue;
            }
            let pos = *i;
            *i += 1;
            let Some(mut v) = self.read_at(h, self.abs(slot)?, pos, true)? else {
                continue;
            };
            if map && slot == root {
                v = self.call(h, x, self.arg(a, 1)?, &[v, number(pos), o])?;
            }
            if left > 0 && self.is_array(h, v)? {
                if stack.len() >= super::super::MAX_FRAMES {
                    return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
                }
                let next = self.tpush(v)?;
                let l = self.length_of(h, v)? as u64;
                self.heap
                    .retry(|_| Ok(stack.try_push((next, l, 0, left - 1))?))?;
            } else {
                self.check_length(to + 1)?;
                self.write_at(h, out, to, Some(v), true)?;
                to += 1;
            }
        }
        Ok(out)
    }
    fn join_items(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        len: u64,
        sep: crate::StrRef,
        locale: bool,
    ) -> X<Value> {
        let mut text = self.text_buffer()?;
        let name = if locale {
            let name = self.heap.intern_str("toLocaleString")?;
            self.tpush(name.into())?;
            Some(name)
        } else {
            None
        };
        for i in 0..len {
            if i != 0 {
                self.append_string(h, &mut text, sep)?;
            }
            let v = self.read_item(h, o, i)?;
            if v.is_undefined() || v.is_null() {
                continue;
            }
            let mark = self.tpush(v)?;
            let v = if let Some(name) = name {
                let f = self.get(h, v, Key::Prop(PropertyKey::String(name)))?;
                let r = self.call(h, f, v, &[])?;
                self.tpush(r)?;
                r
            } else {
                v
            };
            let s = self.string_of(h, v)?;
            self.tpush(s.into())?;
            self.append_string(h, &mut text, s)?;
            self.trunc(mark);
        }
        Ok(self.heap.alloc_string(crate::StrView::Utf16(&text))?.into())
    }
    fn compare_items(
        &mut self,
        h: &mut dyn Host,
        x: Value,
        y: Value,
        cmp: Value,
        typed: bool,
    ) -> X<bool> {
        self.charge(h, 1)?;
        if x.is_undefined() || y.is_undefined() {
            return Ok(!x.is_undefined());
        }
        self.rooted(|e| {
            if !cmp.is_undefined() {
                let v = e.call(h, cmp, Value::UNDEFINED, &[x, y])?;
                e.tpush(v)?;
                return Ok(e.number_of(h, v)? < 0.0);
            }
            if typed {
                if x.bigint().is_some() {
                    return Ok(e.compare_big(h, x, y)?.ok_or_else(fault)?.is_lt());
                }
                let a = x.as_number().ok_or_else(fault)?;
                let b = y.as_number().ok_or_else(fault)?;
                return Ok(!a.is_nan()
                    && (b.is_nan()
                        || a < b
                        || (a == 0.0
                            && b == 0.0
                            && a.is_sign_negative()
                            && b.is_sign_positive())));
            }
            let a = e.string_of(h, x)?;
            e.tpush(a.into())?;
            let b = e.string_of(h, y)?;
            e.tpush(b.into())?;
            e.str_less(a, b)
        })
    }
    /// SortIndexedProperties (§23.1.3.30.1). Collect before comparing,
    /// merge stably over rooted registers and only then write back.
    pub(super) fn array_sort(
        &mut self,
        h: &mut dyn Host,
        o: Value,
        len: u64,
        cmp: Value,
        copy: bool,
        typed: bool,
    ) -> X<Value> {
        let out = if !copy {
            o
        } else if typed {
            let t = self.typed(o)?.ok_or_else(fault)?;
            self.typed_create_same(h, t, len as usize)?
        } else {
            self.sized_array(h, len)?
        };
        let mut src = self.heap.registers_len();
        for i in 0..len {
            if let Some(v) = self.read_at(h, o, i, !copy)? {
                self.tpush(v)?;
            }
        }
        let mut dst = self.heap.registers_len();
        let size = dst.checked_sub(src).ok_or_else(fault)?;
        self.grow_registers(dst, size)?;
        let mut width = 1u32;
        while width < size {
            let mut left = 0;
            while left < size {
                let mid = left.saturating_add(width).min(size);
                let end = mid.saturating_add(width).min(size);
                let (mut lo, mut hi) = (left, mid);
                for k in left..end {
                    self.charge(h, 1)?;
                    let take_hi = lo == mid
                        || hi < end
                            && self.compare_items(
                                h,
                                self.abs(src + hi)?,
                                self.abs(src + lo)?,
                                cmp,
                                typed,
                            )?;
                    let index = if take_hi {
                        hi += 1;
                        hi - 1
                    } else {
                        lo += 1;
                        lo - 1
                    };
                    self.set_abs(dst + k, self.abs(src + index)?)?;
                }
                left = end;
            }
            core::mem::swap(&mut src, &mut dst);
            width = width.saturating_mul(2);
        }
        for i in 0..size {
            self.write_at(h, out, u64::from(i), Some(self.abs(src + i)?), copy)?;
        }
        for i in u64::from(size)..len {
            self.write_at(h, out, i, None, false)?;
        }
        Ok(out)
    }
}
