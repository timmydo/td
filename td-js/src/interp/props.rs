//! Properties (ECMA-262 §7.3, §10.1, §10.4.2): ordinary objects' [[Get]],
//! [[Set]], [[HasProperty]], [[Delete]] and [[DefineOwnProperty]] for
//! data and accessor properties, Array exotic objects' dense elements and
//! `length`, primitives' properties, and `for`-`in` enumeration
//! (§14.7.5.9).
//!
//! A key that is an array index is kept as its number; as the key of an
//! ordinary object it is the atom of its decimal string. Reads never
//! allocate a key: a string with no atom names no property anywhere.

use super::ops::Hint;
use super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey, StrView};
use crate::value::{ObjRef, StrRef, Value, ValueKind};
use td_alloc::BudgetVec;

/// The most holes an array write fills to keep its elements dense; past
/// it the index is an ordinary property.
const DENSE_GAP: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    /// An array index (§6.1.7), below 2³² − 1.
    Index(u32),
    Prop(PropertyKey),
    /// A string no atom holds: no object has it.
    Missing,
}

/// An own property as found.
enum Own {
    None,
    Data(Value, Attrs),
    Accessor(Value, Value, Attrs),
}

/// The array index a canonical numeric string names (§6.1.7).
fn index_of(view: StrView<'_>) -> Option<u32> {
    let len = view.len();
    if len == 0 || len > 10 {
        return None;
    }
    let mut units = view.units();
    let first = Clone::clone(&units).next()?;
    if first == u16::from(b'0') && len > 1 {
        return None;
    }
    let mut n: u64 = 0;
    for u in units.by_ref() {
        let d = u.checked_sub(u16::from(b'0')).filter(|&d| d <= 9)?;
        n = n * 10 + u64::from(d);
    }
    (n < u64::from(u32::MAX)).then_some(n as u32)
}

fn decimal(i: u32, buf: &mut [u8; 10]) -> &[u8] {
    let mut n = i;
    let mut at = buf.len();
    loop {
        at -= 1;
        if let Some(slot) = buf.get_mut(at) {
            *slot = b'0' + (n % 10) as u8;
        }
        n /= 10;
        if n == 0 || at == 0 {
            break;
        }
    }
    buf.get(at..).unwrap_or(&[])
}

impl Engine {
    /// The atom of index `i`'s string; with `create`, made if missing.
    pub(crate) fn index_atom(&mut self, i: u32, create: bool) -> X<Option<StrRef>> {
        let mut buf = [0u8; 10];
        let text = decimal(i, &mut buf);
        if let Some(a) = self.heap.lookup_atom(StrView::Latin1(text)) {
            return Ok(Some(a));
        }
        if !create {
            return Ok(None);
        }
        let s = self.heap.alloc_string(StrView::Latin1(text))?;
        Ok(Some(self.heap.intern(s)?))
    }

    /// ToPropertyKey (§7.1.19); with `create` a string key is interned,
    /// else looked up.
    pub(crate) fn key_of(&mut self, host: &mut dyn Host, v: Value, create: bool) -> X<Key> {
        if let Some(i) = v.as_int() {
            if i >= 0 {
                return Ok(Key::Index(i as u32));
            }
        }
        if let Some(x) = v.as_number() {
            if (0.0..4_294_967_295.0).contains(&x) && x == f64::from(x as u32) {
                return Ok(Key::Index(x as u32));
            }
        }
        if let Some(s) = v.symbol() {
            return Ok(Key::Prop(PropertyKey::Symbol(s)));
        }
        let mark = self.heap.registers_len();
        let r = (|| -> X<Key> {
            let p = self.primitive_of(host, v, Hint::String)?;
            if let Some(s) = p.symbol() {
                return Ok(Key::Prop(PropertyKey::Symbol(s)));
            }
            let s = self.string_of(host, p)?;
            self.tpush(s.into())?;
            if self.heap.is_atom(s)? {
                let view = self.heap.string(s)?;
                return Ok(match index_of(view) {
                    Some(i) => Key::Index(i),
                    None => Key::Prop(PropertyKey::String(s)),
                });
            }
            self.heap.flatten(s)?;
            let view = self.heap.string(s)?;
            if let Some(i) = index_of(view) {
                return Ok(Key::Index(i));
            }
            if create {
                Ok(Key::Prop(PropertyKey::String(self.heap.intern(s)?)))
            } else {
                Ok(match self.heap.lookup_atom(view) {
                    Some(a) => Key::Prop(PropertyKey::String(a)),
                    None => Key::Missing,
                })
            }
        })();
        self.trunc(mark);
        r
    }

    fn is_length(&self, key: Key) -> X<bool> {
        Ok(key == self.intr_key(I::Length)?)
    }

    /// The key as an ordinary object holds it, none if no atom exists and
    /// `create` is false.
    fn ordinary_key(&mut self, key: Key, create: bool) -> X<Option<PropertyKey>> {
        Ok(match key {
            Key::Prop(k) => Some(k),
            Key::Index(i) => self.index_atom(i, create)?.map(PropertyKey::String),
            Key::Missing => None,
        })
    }

    fn own(&mut self, o: ObjRef, key: Key) -> X<Own> {
        if let Class::Array { elements, length } = self.heap.class(o)? {
            match key {
                Key::Index(i) => {
                    if let Some(&v) = elements.get(i as usize) {
                        if v != Value::HOLE {
                            return Ok(Own::Data(v, Attrs::DEFAULT));
                        }
                        return Ok(Own::None);
                    }
                    if i >= *length {
                        return Ok(Own::None);
                    }
                }
                _ if self.is_length(key)? => {
                    let len = Value::number(f64::from(*length));
                    return Ok(Own::Data(len, Attrs::new(Attrs::WRITABLE)));
                }
                _ => {}
            }
        }
        let Some(k) = self.ordinary_key(key, false)? else {
            return Ok(Own::None);
        };
        Ok(match self.heap.get_own(o, k)? {
            None => Own::None,
            Some((v, attrs)) if attrs.has(Attrs::ACCESSOR) => {
                let pair = v.object().ok_or_else(fault)?;
                match self.heap.class(pair)? {
                    Class::Accessor { get, set } => Own::Accessor(*get, *set, attrs),
                    _ => return Err(fault()),
                }
            }
            Some((v, attrs)) => Own::Data(v, attrs),
        })
    }

    /// Where a primitive's properties are looked up; the wrapper
    /// prototypes come with the built-ins.
    fn proto_of_primitive(&self) -> X<ObjRef> {
        self.intr_obj(I::ObjectProto)
    }

    pub(crate) fn read_error(&mut self, base: Value, key: Value) -> super::Abrupt {
        self.throw(
            ErrorKind::Type,
            &[
                Piece::S("Cannot read properties of "),
                Piece::V(base),
                Piece::S(" (reading '"),
                Piece::V(key),
                Piece::S("')"),
            ],
        )
    }

    pub(crate) fn write_error(&mut self, base: Value, key: Value) -> super::Abrupt {
        self.throw(
            ErrorKind::Type,
            &[
                Piece::S("Cannot set properties of "),
                Piece::V(base),
                Piece::S(" (setting '"),
                Piece::V(key),
                Piece::S("')"),
            ],
        )
    }

    fn key_value(key: Key) -> Value {
        match key {
            Key::Index(i) => Value::number(f64::from(i)),
            Key::Prop(k) => k.value(),
            Key::Missing => Value::UNDEFINED,
        }
    }

    /// [[Get]] with `base` the receiver (§7.3.2, §10.1.8). `base` must be
    /// rooted.
    pub(crate) fn get(&mut self, host: &mut dyn Host, base: Value, key: Key) -> X<Value> {
        let mut at = match base.kind() {
            ValueKind::Object => base.object().ok_or_else(fault)?,
            ValueKind::String => {
                let s = base.string().ok_or_else(fault)?;
                let len = self.heap.string_len(s)?;
                if let Key::Index(i) = key {
                    if (i as usize) < len {
                        self.heap.flatten(s)?;
                        let unit = match self.heap.string(s)? {
                            StrView::Latin1(b) => b.get(i as usize).map(|&b| u16::from(b)),
                            StrView::Utf16(u) => u.get(i as usize).copied(),
                        }
                        .ok_or_else(fault)?;
                        return Ok(self.heap.alloc_string(StrView::Utf16(&[unit]))?.into());
                    }
                }
                if self.is_length(key)? {
                    return Ok(Value::number(len as f64));
                }
                self.proto_of_primitive()?
            }
            ValueKind::Undefined | ValueKind::Null => {
                return Err(self.read_error(base, Self::key_value(key)))
            }
            _ => self.proto_of_primitive()?,
        };
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            match self.own(at, key)? {
                Own::Data(v, _) => return Ok(v),
                Own::Accessor(getter, ..) => {
                    if getter.is_undefined() {
                        return Ok(Value::UNDEFINED);
                    }
                    return self.call(host, getter, base, &[]);
                }
                Own::None => match self.heap.proto(at)? {
                    Some(p) => at = p,
                    None => return Ok(Value::UNDEFINED),
                },
            }
        }
        Err(fault())
    }

    /// [[HasProperty]] (§7.3.12).
    pub(crate) fn has(&mut self, _host: &mut dyn Host, o: ObjRef, key: Key) -> X<bool> {
        let mut at = o;
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            if !matches!(self.own(at, key)?, Own::None) {
                return Ok(true);
            }
            match self.heap.proto(at)? {
                Some(p) => at = p,
                None => return Ok(false),
            }
        }
        Err(fault())
    }

    /// [[Set]] with `base` the receiver (§7.3.4, §10.1.9); a failure throws
    /// TypeError in strict code. `base` and `v` must be rooted.
    pub(crate) fn set(
        &mut self,
        host: &mut dyn Host,
        base: Value,
        key: Key,
        v: Value,
        strict: bool,
    ) -> X<()> {
        let Some(o) = base.object() else {
            if base.is_undefined() || base.is_null() {
                return Err(self.write_error(base, Self::key_value(key)));
            }
            if strict {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[
                        Piece::S("Cannot create property '"),
                        Piece::V(Self::key_value(key)),
                        Piece::S("' on "),
                        Piece::V(base),
                    ],
                ));
            }
            return Ok(());
        };
        let mut at = o;
        let limit = self.heap.counts().objects;
        let mut failed = false;
        for _ in 0..=limit {
            match self.own(at, key)? {
                Own::Data(_, attrs) => {
                    if !attrs.has(Attrs::WRITABLE) {
                        failed = true;
                    } else if at == o {
                        return self.write_own(host, o, key, v);
                    }
                    break;
                }
                Own::Accessor(_, setter, _) => {
                    if setter.is_undefined() {
                        failed = true;
                        break;
                    }
                    self.call(host, setter, base, &[v])?;
                    return Ok(());
                }
                Own::None => match self.heap.proto(at)? {
                    Some(p) => at = p,
                    None => break,
                },
            }
        }
        if failed {
            if strict {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[
                        Piece::S("Cannot assign to read only property '"),
                        Piece::V(Self::key_value(key)),
                        Piece::S("' of object"),
                    ],
                ));
            }
            return Ok(());
        }
        self.write_own(host, o, key, v)
    }

    /// Writes an own data property, adding it when absent.
    fn write_own(&mut self, host: &mut dyn Host, o: ObjRef, key: Key, v: Value) -> X<()> {
        if matches!(self.heap.class(o)?, Class::Array { .. }) {
            if let Key::Index(i) = key {
                return self.array_put(o, i, v);
            }
            if self.is_length(key)? {
                return self.set_length(host, o, v);
            }
        }
        let k = self.ordinary_key(key, true)?.ok_or_else(fault)?;
        if !self.heap.set_own(o, k, v)? {
            self.heap.define_own(o, k, v, Attrs::DEFAULT)?;
        }
        Ok(())
    }

    /// CreateDataProperty (§7.3.5), an object literal's field.
    pub(crate) fn define_data(&mut self, o: Value, key: Key, v: Value) -> X<()> {
        let o = o.object().ok_or_else(fault)?;
        if matches!(self.heap.class(o)?, Class::Array { .. }) {
            if let Key::Index(i) = key {
                return self.array_put(o, i, v);
            }
        }
        let k = self.ordinary_key(key, true)?.ok_or_else(fault)?;
        self.heap.define_own(o, k, v, Attrs::DEFAULT)?;
        Ok(())
    }

    /// An object literal's getter or setter (§13.2.5.5, §15.4.5).
    pub(crate) fn define_accessor(&mut self, o: Value, key: Key, f: Value, getter: bool) -> X<()> {
        let o = o.object().ok_or_else(fault)?;
        let k = self.ordinary_key(key, true)?.ok_or_else(fault)?;
        // An index's atom may be new, held by nothing until defined.
        let mark = self.tpush(k.value())?;
        let r = self.define_accessor_keyed(o, k, f, getter);
        self.trunc(mark);
        r
    }

    fn define_accessor_keyed(
        &mut self,
        o: ObjRef,
        k: PropertyKey,
        f: Value,
        getter: bool,
    ) -> X<()> {
        let existing = match self.heap.get_own(o, k)? {
            Some((v, attrs)) if attrs.has(Attrs::ACCESSOR) => v.object(),
            _ => None,
        };
        if let Some(pair) = existing {
            if let Class::Accessor { get, set } = self.heap.class_mut(pair)? {
                if getter {
                    *get = f;
                } else {
                    *set = f;
                }
                return Ok(());
            }
            return Err(fault());
        }
        let (get, set) = if getter {
            (f, Value::UNDEFINED)
        } else {
            (Value::UNDEFINED, f)
        };
        let pair = self.heap.alloc_class(None, Class::Accessor { get, set })?;
        let attrs = Attrs::new(Attrs::ACCESSOR | Attrs::ENUMERABLE | Attrs::CONFIGURABLE);
        self.heap.define_own(o, k, pair.into(), attrs)?;
        Ok(())
    }

    /// [[Delete]] (§10.1.10); a non-configurable property is kept, which
    /// throws TypeError in strict code.
    pub(crate) fn delete(&mut self, base: Value, key: Key, strict: bool) -> X<bool> {
        let Some(o) = base.object() else {
            // A string's indices and `length` are its own, non-configurable
            // (§10.4.3); other primitives' properties are their prototype's.
            let kept = match base.string() {
                Some(s) => match key {
                    Key::Index(i) => (i as usize) < self.heap.string_len(s)?,
                    _ => self.is_length(key)?,
                },
                None => false,
            };
            if kept && strict {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[
                        Piece::S("Cannot delete property '"),
                        Piece::V(Self::key_value(key)),
                        Piece::S("' of "),
                        Piece::V(base),
                    ],
                ));
            }
            return Ok(!kept);
        };
        if let Class::Array { elements, .. } = self.heap.class_mut(o)? {
            if let Key::Index(i) = key {
                if let Some(slot) = elements.get_mut(i as usize) {
                    *slot = Value::HOLE;
                    return Ok(true);
                }
            }
        }
        let kept = if matches!(self.heap.class(o)?, Class::Array { .. }) && self.is_length(key)? {
            true
        } else {
            match self.ordinary_key(key, false)? {
                None => false,
                Some(k) => match self.heap.get_own(o, k)? {
                    None => false,
                    Some((_, attrs)) if !attrs.has(Attrs::CONFIGURABLE) => true,
                    Some(_) => {
                        self.heap.delete_own(o, k)?;
                        false
                    }
                },
            }
        };
        if kept && strict {
            return Err(self.throw(
                ErrorKind::Type,
                &[
                    Piece::S("Cannot delete property '"),
                    Piece::V(Self::key_value(key)),
                    Piece::S("' of object"),
                ],
            ));
        }
        Ok(!kept)
    }

    // Arrays.

    pub(crate) fn new_array(&mut self) -> X<ObjRef> {
        let proto = self.intr_obj(I::ArrayProto)?;
        let elements = self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        Ok(self.heap.alloc_class(
            Some(proto),
            Class::Array {
                elements,
                length: 0,
            },
        )?)
    }

    /// Appends to an array literal: a value, or a hole for an elision.
    pub(crate) fn array_append(&mut self, arr: ObjRef, v: Value) -> X<()> {
        let length = match self.heap.class(arr)? {
            Class::Array { length, .. } => *length,
            _ => return Err(fault()),
        };
        if length == u32::MAX - 1 {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid array length")]));
        }
        self.heap.reserve_elements(arr, 1)?;
        match self.heap.class_mut(arr)? {
            Class::Array { elements, length } => {
                elements.push_within_capacity(v).map_err(|_| fault())?;
                *length = elements.len() as u32;
                Ok(())
            }
            _ => Err(fault()),
        }
    }

    /// Writes element `i`, dense when near the end, else as an ordinary
    /// property; `length` follows (§10.4.2.1).
    fn array_put(&mut self, arr: ObjRef, i: u32, v: Value) -> X<()> {
        let dense = match self.heap.class(arr)? {
            Class::Array { elements, .. } => elements.len() as u32,
            _ => return Err(fault()),
        };
        if i < dense {
            if let Class::Array { elements, .. } = self.heap.class_mut(arr)? {
                *elements.get_mut(i as usize).ok_or_else(fault)? = v;
            }
            return Ok(());
        }
        let gap = i - dense;
        if gap <= DENSE_GAP {
            // Sparse entries at those indices would be shadowed: move none
            // in, so take the dense path only past every sparse index.
            let sparse = match self.heap.class(arr)? {
                Class::Array { length, .. } => *length > dense,
                _ => false,
            };
            if !sparse {
                self.heap.reserve_elements(arr, gap as usize + 1)?;
                if let Class::Array { elements, length } = self.heap.class_mut(arr)? {
                    for _ in 0..gap {
                        elements
                            .push_within_capacity(Value::HOLE)
                            .map_err(|_| fault())?;
                    }
                    elements.push_within_capacity(v).map_err(|_| fault())?;
                    *length = (*length).max(i + 1);
                }
                return Ok(());
            }
        }
        let key = self.index_atom(i, true)?.ok_or_else(fault)?;
        let k = PropertyKey::String(key);
        if !self.heap.set_own(arr, k, v)? {
            self.heap.define_own(arr, k, v, Attrs::DEFAULT)?;
        }
        if let Class::Array { length, .. } = self.heap.class_mut(arr)? {
            *length = (*length).max(i + 1);
        }
        Ok(())
    }

    /// ArraySetLength (§10.4.2.4).
    fn set_length(&mut self, host: &mut dyn Host, arr: ObjRef, v: Value) -> X<()> {
        // ToUint32, then ToNumber again, as §10.4.2.4 steps 3 and 4 have it.
        let len = super::numconv::to_uint32(self.number_of(host, v)?);
        let n = self.number_of(host, v)?;
        if f64::from(len) != n {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid array length")]));
        }
        let (dense, old) = match self.heap.class(arr)? {
            Class::Array { elements, length } => (elements.len() as u32, *length),
            _ => return Err(fault()),
        };
        if old > dense && len < old {
            // Sparse elements at or past the new length go; the keys are
            // gathered, after a collection if refused, before anything
            // changes.
            let mut keys: BudgetVec<PropertyKey> =
                self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
            // Only a refusal collects and gathers again; a fault ends here.
            self.heap.retry(|h| {
                keys.clear();
                h.own_keys(arr, &mut keys)
            })?;
            for &k in keys.iter() {
                if let PropertyKey::String(s) = k {
                    if index_of(self.heap.string(s)?).is_some_and(|i| i >= len) {
                        self.heap.delete_own(arr, k)?;
                    }
                }
            }
        }
        if let Class::Array { elements, length } = self.heap.class_mut(arr)? {
            if (len as usize) < elements.len() {
                elements.truncate(len as usize);
            }
            *length = len;
        }
        Ok(())
    }

    // Enumeration.

    /// An object's own enumerable string keys in property order: indices
    /// ascending, then strings as added; every own key goes to `seen`.
    fn enum_keys(&mut self, o: ObjRef, out: &mut BudgetVec<Value>, seen: &mut KeySet) -> X<()> {
        if let Class::Array { elements, .. } = self.heap.class(o)? {
            let n = elements.len();
            BudgetVec::try_reserve(out, n)
                .map_err(|_| super::Abrupt::from(crate::Termination::OutOfMemory))?;
            for i in 0..n {
                let present = match self.heap.class(o)? {
                    Class::Array { elements, .. } => {
                        elements.get(i).is_some_and(|&v| v != Value::HOLE)
                    }
                    _ => false,
                };
                if present {
                    let k = Value::int(i32::try_from(i).map_err(|_| fault())?);
                    if seen.add(k)? {
                        out.push_within_capacity(k).map_err(|_| fault())?;
                    }
                }
            }
        }
        let mut keys: BudgetVec<PropertyKey> =
            self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        if self.heap.own_keys(o, &mut keys).is_err() {
            self.heap.collect_now()?;
            keys.clear();
            self.heap.own_keys(o, &mut keys)?;
        }
        BudgetVec::try_reserve(out, keys.len())
            .map_err(|_| super::Abrupt::from(crate::Termination::OutOfMemory))?;
        // Indices first, ascending; the rest in order.
        let mut indices: BudgetVec<u32> = self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        for &k in keys.iter() {
            if let PropertyKey::String(s) = k {
                if let Some(i) = index_of(self.heap.string(s)?) {
                    indices
                        .try_push(i)
                        .map_err(|_| super::Abrupt::from(crate::Termination::OutOfMemory))?;
                }
            }
        }
        indices.sort_unstable();
        for &i in indices.iter() {
            let k = Value::number(f64::from(i));
            let atom = self.index_atom(i, false)?.ok_or_else(fault)?;
            let enumerable = matches!(
                self.heap.get_own(o, PropertyKey::String(atom))?,
                Some((_, a)) if a.has(Attrs::ENUMERABLE)
            );
            if seen.add(k)? && enumerable {
                out.push_within_capacity(k).map_err(|_| fault())?;
            }
        }
        for &k in keys.iter() {
            let PropertyKey::String(s) = k else { continue };
            if index_of(self.heap.string(s)?).is_some() {
                continue;
            }
            let enumerable =
                matches!(self.heap.get_own(o, k)?, Some((_, a)) if a.has(Attrs::ENUMERABLE));
            let v: Value = s.into();
            if seen.add(v)? && enumerable {
                out.push_within_capacity(v).map_err(|_| fault())?;
            }
        }
        Ok(())
    }

    /// EnumerateObjectProperties (§14.7.5.9): the keys of the object and
    /// its prototypes, each once, a shadowed one not at all.
    pub(crate) fn for_in_start(&mut self, v: Value) -> X<ObjRef> {
        let target = if v.is_undefined() || v.is_null() {
            Value::UNDEFINED
        } else {
            v
        };
        let keys = self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        let it = self.heap.alloc_class(
            None,
            Class::ForIn {
                target,
                keys,
                next: 0,
            },
        )?;
        let mark = self.tpush(it.into())?;
        // Gathering the keys changes nothing until it stores them: a refusal
        // collects and gathers again once.
        let r = match self.fill_keys(it, target) {
            Err(super::Abrupt::Term(crate::Termination::OutOfMemory)) => {
                self.heap.collect_now()?;
                self.fill_keys(it, target)
            }
            done => done,
        };
        self.trunc(mark);
        r?;
        Ok(it)
    }

    fn fill_keys(&mut self, it: ObjRef, target: Value) -> X<()> {
        let mut out: BudgetVec<Value> = self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        let mut seen = KeySet::new(&self.heap.budget)?;
        let mut at = match target.kind() {
            ValueKind::Object => target.object(),
            ValueKind::Undefined => None,
            ValueKind::String => {
                let len = self.heap.string_len(target.string().ok_or_else(fault)?)?;
                BudgetVec::try_reserve(&mut out, len)
                    .map_err(|_| super::Abrupt::from(crate::Termination::OutOfMemory))?;
                for i in 0..len {
                    let k = Value::int(i32::try_from(i).map_err(|_| fault())?);
                    seen.add(k)?;
                    out.push_within_capacity(k).map_err(|_| fault())?;
                }
                Some(self.proto_of_primitive()?)
            }
            _ => Some(self.proto_of_primitive()?),
        };
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            let Some(o) = at else { break };
            self.enum_keys(o, &mut out, &mut seen)?;
            at = self.heap.proto(o)?;
        }
        // No allocation between the keys' collection and their move into
        // the enumeration, which traces them from here on.
        match self.heap.class_mut(it)? {
            Class::ForIn { keys, .. } => *keys = out,
            _ => return Err(fault()),
        }
        Ok(())
    }

    /// Whether the property a lookup of `key` from `o` finds is still
    /// enumerable (§14.7.5.9): one deleted before it is processed is
    /// ignored, a non-enumerable one it uncovered included.
    fn still_enumerable(&mut self, _host: &mut dyn Host, o: ObjRef, key: Key) -> X<bool> {
        let mut at = o;
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            match self.own(at, key)? {
                Own::None => {}
                Own::Data(_, attrs) | Own::Accessor(_, _, attrs) => {
                    return Ok(attrs.has(Attrs::ENUMERABLE));
                }
            }
            match self.heap.proto(at)? {
                Some(p) => at = p,
                None => return Ok(false),
            }
        }
        Err(fault())
    }

    /// The next key still present, as a string, or none when done.
    pub(crate) fn for_in_next(&mut self, host: &mut dyn Host, it: ObjRef) -> X<Option<Value>> {
        loop {
            let (target, key) = match self.heap.class_mut(it)? {
                Class::ForIn { target, keys, next } => {
                    let Some(&k) = keys.get(*next as usize) else {
                        return Ok(None);
                    };
                    *next += 1;
                    (*target, k)
                }
                _ => return Err(fault()),
            };
            let k = match key.as_number() {
                Some(i) => Key::Index(i as u32),
                None => Key::Prop(PropertyKey::String(key.string().ok_or_else(fault)?)),
            };
            // A primitive is enumerated as its wrapper (§14.7.5.6 ToObject):
            // a string's own indices stay, fixed (§10.4.3); every other key
            // is its prototype's, and goes if deleted there.
            let present = match target.object() {
                Some(o) => self.still_enumerable(host, o, k)?,
                None if target.is_undefined() => false,
                None => {
                    let own_index = match (target.string(), k) {
                        (Some(s), Key::Index(i)) => (i as usize) < self.heap.string_len(s)?,
                        _ => false,
                    };
                    if own_index {
                        true
                    } else {
                        let proto = self.proto_of_primitive()?;
                        self.still_enumerable(host, proto, k)?
                    }
                }
            };
            if !present {
                continue;
            }
            return Ok(Some(match key.as_number() {
                Some(i) => self.number_string(i)?.into(),
                None => key,
            }));
        }
    }
}

/// A set of keys by their bits, open-addressed: atoms and indices are
/// equal exactly when their bits are.
struct KeySet {
    table: BudgetVec<u64>,
    len: usize,
}

impl KeySet {
    fn new(budget: &td_alloc::Budget) -> X<KeySet> {
        Ok(KeySet {
            table: BudgetVec::filled(budget, 16, 0)
                .map_err(|_| super::Abrupt::from(crate::Termination::OutOfMemory))?,
            len: 0,
        })
    }

    fn mix(bits: u64) -> u64 {
        let x = bits.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^ (x >> 29)
    }

    /// Adds `v`, whose bits are never zero; whether it was new.
    fn add(&mut self, v: Value) -> X<bool> {
        if (self.len + 1) * 2 > self.table.len() {
            let size = self.table.len().saturating_mul(2);
            let grown = BudgetVec::filled(self.table.budget(), size, 0)
                .map_err(|_| super::Abrupt::from(crate::Termination::OutOfMemory))?;
            let old = core::mem::replace(&mut self.table, grown);
            self.len = 0;
            for &bits in old.iter() {
                if bits != 0 {
                    self.place(bits)?;
                }
            }
        }
        self.place(v.bits())
    }

    fn place(&mut self, bits: u64) -> X<bool> {
        let mask = self.table.len() - 1;
        let mut at = (Self::mix(bits) as usize) & mask;
        for _ in 0..self.table.len() {
            let slot = self.table.get_mut(at).ok_or_else(fault)?;
            if *slot == bits {
                return Ok(false);
            }
            if *slot == 0 {
                *slot = bits;
                self.len += 1;
                return Ok(true);
            }
            at = (at + 1) & mask;
        }
        Err(fault())
    }
}
