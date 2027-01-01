//! Properties (ECMA-262 §7.3, §10.1, §10.4.2): ordinary objects' [[Get]],
//! [[Set]], [[HasProperty]], [[Delete]] and [[DefineOwnProperty]] for
//! data and accessor properties, Array exotic objects' dense elements and
//! `length`, primitives' properties, and `for`-`in` enumeration
//! (§14.7.5.9).
//!
//! A key that is an array index is kept as its number; as the key of an
//! ordinary object it is the atom of its decimal string. Reads probe
//! without interning missing names. A proxy still sees the full key.

use super::ops::Hint;
use super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use crate::heap::object::{Class, Enumeration};
use crate::heap::{Attrs, Fault, Heap, PropertyKey, StrView, Termination};
use crate::value::{EnvRef, ObjRef, StrRef, Value, ValueKind};
use td_alloc::{Budget, BudgetBox, BudgetError, BudgetVec};

/// The most holes an array write fills to keep its elements dense; past
/// it the index is an ordinary property.
const DENSE_GAP: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    /// An array index (§6.1.7), below 2³² − 1.
    Index(u32),
    Prop(PropertyKey),
    Missing(StrRef),
}

/// An own property as found.
pub(crate) enum Own {
    None,
    Data(Value, Attrs),
    Accessor(Value, Value, Attrs),
}

impl Own {
    pub(super) fn descriptor(&self) -> Option<Desc> {
        let (mut d, a) = match *self {
            Own::None => return None,
            Own::Data(v, a) => (
                Desc {
                    value: Some(v),
                    writable: Some(a.has(Attrs::WRITABLE)),
                    ..Desc::default()
                },
                a,
            ),
            Own::Accessor(g, s, a) => (
                Desc {
                    get: Some(g),
                    set: Some(s),
                    ..Desc::default()
                },
                a,
            ),
        };
        d.enumerable = Some(a.has(Attrs::ENUMERABLE));
        d.configurable = Some(a.has(Attrs::CONFIGURABLE));
        Some(d)
    }
}

/// The array index a canonical numeric string names (§6.1.7).
fn index_of(view: StrView<'_>) -> Option<u32> {
    let len = view.len();
    if len == 0 || len > 10 {
        return None;
    }
    let mut units = view.units();
    let first = units.clone().next()?;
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

    /// ToPropertyKey (§7.1.19). Even a previously unseen name may
    /// reach a proxy trap on the prototype chain.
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
                    None => Key::Missing(s),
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
            // A trap can install the missing key before forwarding or
            // before the target's descriptor is checked.
            Key::Missing(s) => self
                .heap
                .lookup_atom(self.heap.string(s)?)
                .map(PropertyKey::String),
        })
    }

    /// [[GetOwnProperty]] (§10.1.5.1, §10.4.2, §10.4.3.1).
    pub(crate) fn own(&mut self, o: ObjRef, key: Key) -> X<Own> {
        if let Some((t, i)) = self.typed_index(o, key)? {
            let Some(v) = self.typed_get(t, i)? else {
                return Ok(Own::None);
            };
            let attrs = if self.heap.buffer(t.view.buffer)?.immutable {
                Attrs::new(Attrs::ENUMERABLE)
            } else {
                Attrs::DEFAULT
            };
            return Ok(Own::Data(v, attrs));
        }
        match self.heap.class(o)? {
            Class::Array { elements, length } => match key {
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
                    let attrs = if self.heap.has_fixed_length(o)? {
                        Attrs::new(0)
                    } else {
                        Attrs::new(Attrs::WRITABLE)
                    };
                    return Ok(Own::Data(len, attrs));
                }
                _ => {}
            },
            Class::Primitive(v) => {
                if let Some(s) = v.string() {
                    let len = self.heap.string_len(s)?;
                    match key {
                        Key::Index(i) if (i as usize) < len => {
                            let unit = self.unit_string(s, i as usize)?;
                            return Ok(Own::Data(unit, Attrs::new(Attrs::ENUMERABLE)));
                        }
                        _ if self.is_length(key)? => {
                            return Ok(Own::Data(Value::number(len as f64), Attrs::new(0)));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        let Some(k) = self.ordinary_key(key, false)? else {
            return Ok(Own::None);
        };
        Ok(match self.heap.get_own(o, k)? {
            None => Own::None,
            Some((v, _))
                if matches!(k, PropertyKey::String(_))
                    && matches!(self.heap.class(o)?, Class::ModuleNamespace) =>
            {
                let value = match self.module_binding(v)? {
                    Some((names, key)) => self.module_get(names, key)?,
                    None => v,
                };
                Own::Data(value, Attrs::new(Attrs::WRITABLE | Attrs::ENUMERABLE))
            }
            Some((v, attrs)) if attrs.has(Attrs::ACCESSOR) => {
                let pair = v.object().ok_or_else(fault)?;
                match self.heap.class(pair)? {
                    Class::Accessor { get, set } => Own::Accessor(*get, *set, attrs),
                    _ => return Err(fault()),
                }
            }
            Some((v, attrs)) => {
                let value = match self.mapped_slot(o, key)? {
                    Some((env, slot)) => self.heap.env_get(env, slot)?,
                    None => v,
                };
                Own::Data(value, attrs)
            }
        })
    }

    /// The one-unit string at `i` of `s`.
    pub(crate) fn unit_string(&mut self, s: StrRef, i: usize) -> X<Value> {
        self.heap.flatten(s)?;
        let unit = match self.heap.string(s)? {
            StrView::Latin1(b) => b.get(i).map(|&b| u16::from(b)),
            StrView::Utf16(u) => u.get(i).copied(),
        }
        .ok_or_else(fault)?;
        Ok(self.heap.alloc_string(StrView::Utf16(&[unit]))?.into())
    }

    /// Where a primitive's properties are looked up: its wrapper's
    /// prototype.
    pub(crate) fn proto_of_primitive(&self, v: Value) -> X<ObjRef> {
        self.intr_obj(match v.kind() {
            ValueKind::Boolean => I::BooleanProto,
            ValueKind::BigInt => I::BigIntProto,
            ValueKind::Number => I::NumberProto,
            ValueKind::String => I::StringProto,
            ValueKind::Symbol => I::SymbolProto,
            _ => I::ObjectProto,
        })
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

    pub(crate) fn key_value(key: Key) -> Value {
        match key {
            Key::Index(i) => Value::number(f64::from(i)),
            Key::Prop(k) => k.value(),
            Key::Missing(s) => s.into(),
        }
    }

    /// [[Get]] with `base` the receiver (§7.3.2, §10.1.8). `base` must be
    /// rooted.
    pub(crate) fn get(&mut self, host: &mut dyn Host, base: Value, key: Key) -> X<Value> {
        self.get_from(host, base, key, base)
    }
    pub(super) fn get_from(
        &mut self,
        host: &mut dyn Host,
        base: Value,
        key: Key,
        receiver: Value,
    ) -> X<Value> {
        let mut at = match base.kind() {
            ValueKind::Object => base.object().ok_or_else(fault)?,
            ValueKind::String => {
                let s = base.string().ok_or_else(fault)?;
                let len = self.heap.string_len(s)?;
                if let Key::Index(i) = key {
                    if (i as usize) < len {
                        return self.unit_string(s, i as usize);
                    }
                }
                if self.is_length(key)? {
                    return Ok(Value::number(len as f64));
                }
                self.proto_of_primitive(base)?
            }
            ValueKind::Undefined | ValueKind::Null => {
                return Err(self.read_error(base, Self::key_value(key)))
            }
            _ => self.proto_of_primitive(base)?,
        };
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            if self.is_proxy(at)? {
                return self.proxy_get(host, at, key, receiver);
            }
            match self.own(at, key)? {
                Own::Data(v, _) => return Ok(v),
                Own::Accessor(getter, ..) => {
                    if getter.is_undefined() {
                        return Ok(Value::UNDEFINED);
                    }
                    return self.call(host, getter, receiver, &[]);
                }
                Own::None if self.typed_index(at, key)?.is_some() => return Ok(Value::UNDEFINED),
                Own::None => match self.heap.proto(at)? {
                    Some(p) => at = p,
                    None => return Ok(Value::UNDEFINED),
                },
            }
        }
        Err(fault())
    }

    /// [[HasProperty]] (§7.3.12).
    pub(crate) fn has(&mut self, host: &mut dyn Host, o: ObjRef, key: Key) -> X<bool> {
        let mut at = o;
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            if self.is_proxy(at)? {
                return self.proxy_presence(host, at, key, false);
            }
            if let Some((t, i)) = self.typed_index(at, key)? {
                return Ok(i < t.length(&self.heap)?.unwrap_or(0));
            }
            // [[HasProperty]] does not read an uninitialized export.
            if matches!(self.heap.class(at)?, Class::ModuleNamespace) {
                return match self.ordinary_key(key, false)? {
                    Some(k) => Ok(self.heap.get_own(at, k)?.is_some()),
                    None => Ok(false),
                };
            }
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
        if self.set_value(host, base, key, v)? || !strict {
            return Ok(());
        }
        if base.object().is_none() {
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
        Err(self.throw(
            ErrorKind::Type,
            &[
                Piece::S("Cannot assign to read only property '"),
                Piece::V(Self::key_value(key)),
                Piece::S("' of "),
                Piece::V(base),
            ],
        ))
    }

    /// OrdinarySet (§10.1.9.2) through the prototype chain: whether the
    /// write took. A primitive receiver takes no data property.
    pub(crate) fn set_value(
        &mut self,
        host: &mut dyn Host,
        base: Value,
        key: Key,
        v: Value,
    ) -> X<bool> {
        self.set_from(host, base, key, v, base)
    }
    pub(super) fn set_from(
        &mut self,
        host: &mut dyn Host,
        base: Value,
        key: Key,
        v: Value,
        receiver: Value,
    ) -> X<bool> {
        let mut at = match base.object() {
            Some(o) => o,
            None => {
                if base.is_undefined() || base.is_null() {
                    return Err(self.write_error(base, Self::key_value(key)));
                }
                if let Some(s) = base.string() {
                    let len = self.heap.string_len(s)?;
                    if matches!(key, Key::Index(i) if (i as usize) < len) || self.is_length(key)? {
                        return Ok(false);
                    }
                }
                self.proto_of_primitive(base)?
            }
        };
        let limit = self.heap.counts().objects;
        for _ in 0..=limit {
            if self.is_proxy(at)? {
                return self.proxy_set(host, at, key, v, receiver);
            }
            if matches!(self.heap.class(at)?, Class::ModuleNamespace) {
                return Ok(false);
            }
            if let Some((t, i)) = self.typed_index(at, key)? {
                if self.heap.buffer(t.view.buffer)?.immutable {
                    return Ok(false);
                }
                if receiver.object() == Some(at) {
                    self.typed_set(host, t, i, v)?;
                    return Ok(true);
                }
                if i >= t.length(&self.heap)?.unwrap_or(0) {
                    return Ok(true);
                }
                break;
            }
            match self.own(at, key)? {
                Own::Data(_, attrs) => {
                    if !attrs.has(Attrs::WRITABLE) {
                        return Ok(false);
                    }
                    break;
                }
                Own::Accessor(_, setter, _) => {
                    if setter.is_undefined() {
                        return Ok(false);
                    }
                    self.call(host, setter, receiver, &[v])?;
                    return Ok(true);
                }
                Own::None => match self.heap.proto(at)? {
                    Some(p) => at = p,
                    None => break,
                },
            }
        }
        let Some(o) = receiver.object() else {
            return Ok(false);
        };
        if self.is_proxy(o)? || matches!(self.heap.class(o)?, Class::ModuleNamespace) {
            return self.rooted(|e| {
                e.tpush(Self::key_value(key))?;
                match e.get_own_property(host, o, key)? {
                    Own::None => e.define_data(host, receiver, key, v),
                    Own::Data(_, a) if a.has(Attrs::WRITABLE) => e.define_property(
                        host,
                        o,
                        key,
                        Desc {
                            value: Some(v),
                            ..Desc::default()
                        },
                    ),
                    _ => Ok(false),
                }
            });
        }
        // The receiver's own property, found again: an accessor met on
        // the way may have changed it.
        match self.own(o, key)? {
            Own::Accessor(..) => Ok(false),
            Own::Data(_, attrs) if !attrs.has(Attrs::WRITABLE) => Ok(false),
            Own::Data(..) => self.write_own(host, o, key, v),
            Own::None => self.write_own(host, o, key, v),
        }
    }

    /// Writes an own data property, adding it when absent and the object
    /// is extensible; whether it took.
    fn write_own(&mut self, host: &mut dyn Host, o: ObjRef, key: Key, v: Value) -> X<bool> {
        if let Some((t, i)) = self.typed_index(o, key)? {
            return self.typed_define(
                host,
                t,
                i,
                Desc {
                    value: Some(v),
                    ..Desc::default()
                },
            );
        }
        if matches!(self.heap.class(o)?, Class::Array { .. }) {
            if let Key::Index(i) = key {
                return self.array_put(o, i, v);
            }
            if self.is_length(key)? {
                return self.set_length(host, o, v);
            }
        }
        let k = self.ordinary_key(key, true)?.ok_or_else(fault)?;
        if let Some((env, slot)) = self.mapped_slot(o, key)? {
            self.heap.env_set(env, slot, v)?;
            return Ok(true);
        }
        if self.heap.set_own(o, k, v)? {
            return Ok(true);
        }
        if !self.heap.is_extensible(o)? {
            return Ok(false);
        }
        self.heap.define_own(o, k, v, Attrs::DEFAULT)?;
        Ok(true)
    }

    /// CreateDataProperty (§7.3.5): an object literal's field, a built-in's
    /// result; whether it took.
    pub(crate) fn define_data(
        &mut self,
        host: &mut dyn Host,
        o: Value,
        key: Key,
        v: Value,
    ) -> X<bool> {
        let o = o.object().ok_or_else(fault)?;
        if matches!(self.heap.class(o)?, Class::Array { .. }) {
            if let Key::Index(i) = key {
                let dense = matches!(self.own(o, key)?, Own::None | Own::Data(_, Attrs::DEFAULT));
                if dense {
                    return self.array_put(o, i, v);
                }
            }
        }
        let desc = Desc {
            value: Some(v),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Desc::default()
        };
        self.define_property(host, o, key, desc)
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
    pub(crate) fn delete(
        &mut self,
        host: &mut dyn Host,
        base: Value,
        key: Key,
        strict: bool,
    ) -> X<bool> {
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
        if self.is_proxy(o)? {
            let ok = self.proxy_presence(host, o, key, true)?;
            if !ok && strict {
                return Err(self.type_error("Proxy refused to delete property"));
            }
            return Ok(ok);
        }
        if let Class::Array { elements, .. } = self.heap.class_mut(o)? {
            if let Key::Index(i) = key {
                if let Some(slot) = elements.get_mut(i as usize) {
                    *slot = Value::HOLE;
                    return Ok(true);
                }
            }
        }
        let fixed_unit = match self.heap.class(o)? {
            Class::TypedArray(_) => {
                if let Some((t, i)) = self.typed_index(o, key)? {
                    i < t.length(&self.heap)?.unwrap_or(0)
                } else {
                    false
                }
            }
            Class::Primitive(p) => match p.string() {
                Some(s) => {
                    let len = self.heap.string_len(s)?;
                    matches!(key, Key::Index(i) if (i as usize) < len) || self.is_length(key)?
                }
                None => false,
            },
            _ => false,
        };
        let kept = if fixed_unit
            || (matches!(self.heap.class(o)?, Class::Array { .. }) && self.is_length(key)?)
        {
            true
        } else {
            match self.ordinary_key(key, false)? {
                None => false,
                Some(k) => match self.heap.get_own(o, k)? {
                    None => false,
                    Some((_, attrs)) if !attrs.has(Attrs::CONFIGURABLE) => true,
                    Some(_) => {
                        self.heap.delete_own(o, k)?;
                        self.unmap_argument(o, key)?;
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
    pub(crate) fn array_put(&mut self, arr: ObjRef, i: u32, v: Value) -> X<bool> {
        let (dense, length) = match self.heap.class(arr)? {
            Class::Array { elements, length } => (elements.len() as u32, *length),
            _ => return Err(fault()),
        };
        if i < dense {
            // A hole is no element: filling one adds a property.
            let hole = match self.heap.class(arr)? {
                Class::Array { elements, .. } => elements.get(i as usize) == Some(&Value::HOLE),
                _ => false,
            };
            if hole && !self.heap.is_extensible(arr)? {
                return Ok(false);
            }
            if let Class::Array { elements, .. } = self.heap.class_mut(arr)? {
                *elements.get_mut(i as usize).ok_or_else(fault)? = v;
            }
            return Ok(true);
        }
        let key = self.index_atom(i, false)?.map(PropertyKey::String);
        let existing = match key {
            Some(k) => self.heap.get_own(arr, k)?.is_some(),
            None => false,
        };
        if !existing
            && (!self.heap.is_extensible(arr)?
                || (i >= length && self.heap.has_fixed_length(arr)?))
        {
            return Ok(false);
        }
        let gap = i - dense;
        // Sparse entries at those indices would be shadowed: move none in,
        // so take the dense path only past every sparse index, or where there
        // is no property at all, as in an array made at its length.
        if gap <= DENSE_GAP && (length <= dense || self.heap.property_count(arr)? == 0) {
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
            return Ok(true);
        }
        let key = self.index_atom(i, true)?.ok_or_else(fault)?;
        let k = PropertyKey::String(key);
        if !self.heap.set_own(arr, k, v)? {
            self.heap.define_own(arr, k, v, Attrs::DEFAULT)?;
        }
        if let Class::Array { length, .. } = self.heap.class_mut(arr)? {
            *length = (*length).max(i + 1);
        }
        Ok(true)
    }

    /// ArraySetLength (§10.4.2.4) from a value; whether it took.
    fn set_length(&mut self, host: &mut dyn Host, arr: ObjRef, v: Value) -> X<bool> {
        let len = self.array_length_of(host, v)?;
        self.set_length_to(host, arr, len)
    }

    /// ToUint32, then ToNumber again, as §10.4.2.4 steps 3 and 4 have it:
    /// a RangeError unless they agree.
    pub(crate) fn array_length_of(&mut self, host: &mut dyn Host, v: Value) -> X<u32> {
        let len = super::numconv::to_uint32(self.number_of(host, v)?);
        let n = self.number_of(host, v)?;
        if f64::from(len) != n {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid array length")]));
        }
        Ok(len)
    }

    /// Sets an array's length, deleting the elements past it from the
    /// last down, stopping above a non-configurable one; whether every
    /// one went.
    pub(crate) fn set_length_to(&mut self, host: &mut dyn Host, arr: ObjRef, len: u32) -> X<bool> {
        let (dense, old) = match self.heap.class(arr)? {
            Class::Array { elements, length } => (elements.len() as u32, *length),
            _ => return Err(fault()),
        };
        if len == old {
            return Ok(true);
        }
        if self.heap.has_fixed_length(arr)? {
            return Ok(false);
        }
        let mut new_len = len;
        if old > dense && len < old {
            // Sparse elements at or past the new length go, but none at or
            // below the highest non-configurable one.
            let mut keys: BudgetVec<PropertyKey> =
                self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
            // Only a refusal collects and gathers again; a fault ends here.
            self.heap.retry(|h| {
                keys.clear();
                h.own_keys(arr, &mut keys)
            })?;
            // Charged before any element goes.
            self.charge(host, u32::try_from(keys.len()).unwrap_or(u32::MAX))?;
            for &k in keys.iter() {
                if let PropertyKey::String(s) = k {
                    if let Some(i) = index_of(self.heap.string(s)?) {
                        let fixed = matches!(
                            self.heap.get_own(arr, k)?,
                            Some((_, a)) if !a.has(Attrs::CONFIGURABLE)
                        );
                        if fixed && i >= new_len {
                            new_len = i + 1;
                        }
                    }
                }
            }
            for &k in keys.iter() {
                if let PropertyKey::String(s) = k {
                    if index_of(self.heap.string(s)?).is_some_and(|i| i >= new_len) {
                        self.heap.delete_own(arr, k)?;
                    }
                }
            }
        }
        if let Class::Array { elements, length } = self.heap.class_mut(arr)? {
            if (new_len as usize) < elements.len() {
                elements.truncate(new_len as usize);
            }
            *length = new_len;
        }
        Ok(new_len == len)
    }

    /// Moves an array's dense elements to ordinary properties, so each can
    /// take attributes of its own.
    pub(crate) fn array_to_sparse(&mut self, host: &mut dyn Host, arr: ObjRef) -> X<()> {
        let dense = match self.heap.class(arr)? {
            Class::Array { elements, .. } => elements.len() as u32,
            _ => return Err(fault()),
        };
        // Charged whole before anything moves: a deadline met half way
        // would leave elements both dense and ordinary.
        self.charge(host, dense)?;
        for i in 0..dense {
            let v = match self.heap.class(arr)? {
                Class::Array { elements, .. } => {
                    elements.get(i as usize).copied().ok_or_else(fault)?
                }
                _ => return Err(fault()),
            };
            if v == Value::HOLE {
                continue;
            }
            let key = self.index_atom(i, true)?.ok_or_else(fault)?;
            self.heap
                .define_own(arr, PropertyKey::String(key), v, Attrs::DEFAULT)?;
        }
        if let Class::Array { elements, .. } = self.heap.class_mut(arr)? {
            elements.truncate(0);
        }
        Ok(())
    }

    // Enumeration.

    /// EnumerateObjectProperties (§14.7.5.9). Only visit a prototype
    /// after finishing the object, since each step can run script.
    pub(crate) fn for_in_start(&mut self, host: &mut dyn Host, v: Value) -> X<ObjRef> {
        self.rooted(|e| {
            let target = if v.is_null() || v.is_undefined() {
                Value::UNDEFINED
            } else {
                e.object_of(v)?.into()
            };
            e.tpush(target)?;
            let enumeration = e.heap.retry(|h| {
                let data = Enumeration {
                    keys: BudgetVec::new(&h.budget)?,
                    seen: KeySet::empty(&h.budget)?,
                };
                Ok(BudgetBox::new(&h.budget, data)?)
            })?;
            let remaining = e.heap.counts().objects;
            let it = e.heap.alloc_class(
                None,
                Class::ForIn {
                    target,
                    enumeration,
                    next: 0,
                    remaining,
                },
            )?;
            e.tpush(it.into())?;
            if let Some(o) = target.object() {
                e.enumerate_level(host, it, o)?;
            }
            Ok(it)
        })
    }

    fn enumerate_level(&mut self, host: &mut dyn Host, it: ObjRef, o: ObjRef) -> X<()> {
        self.rooted(|e| {
            e.tpush(o.into())?;
            let list = e.own_keys_list(host, o, Keys::Strings)?;
            e.tpush(list.into())?;
            let n = e.elements_len(list)?;
            e.heap.retry(|heap| {
                let Class::ForIn { enumeration, .. } = heap.class_mut(it)? else {
                    return Err(crate::heap::Fault::Corrupt.into());
                };
                enumeration.keys.try_reserve(n as usize)?;
                Ok(())
            })?;
            for i in 0..n {
                e.charge(host, 1)?;
                let k = e.element(list, i)?;
                let Class::ForIn { enumeration, .. } = e.heap.class_mut(it)? else {
                    return Err(fault());
                };
                enumeration
                    .keys
                    .push_within_capacity(k)
                    .map_err(|_| fault())?;
            }
            let Class::ForIn { target, .. } = e.heap.class_mut(it)? else {
                return Err(fault());
            };
            *target = o.into();
            Ok(())
        })
    }

    pub(crate) fn for_in_next(&mut self, host: &mut dyn Host, it: ObjRef) -> X<Option<Value>> {
        loop {
            self.charge(host, 1)?;
            let hash_key = self.heap.hash_key;
            let Class::ForIn {
                target,
                enumeration,
                next,
                remaining,
            } = self.heap.class_mut(it)?
            else {
                return Err(fault());
            };
            let Some(o) = target.object() else {
                return Ok(None);
            };
            let Some(&k) = enumeration.keys.get(*next) else {
                if *remaining == 0 {
                    return Err(self.recursion_error());
                }
                *remaining -= 1;
                let Some(p) = self.get_prototype(host, o)? else {
                    return Ok(None);
                };
                self.enumerate_level(host, it, p)?;
                continue;
            };
            *next += 1;
            if enumeration.seen.contains(k, hash_key)? {
                continue;
            }
            let attrs = match self.get_own_property(host, o, Self::key_from_list(k)?)? {
                Own::None => continue,
                Own::Data(_, a) | Own::Accessor(_, _, a) => a,
            };
            // Retry just the reservation, never replay the descriptor trap.
            self.heap.retry(|heap| {
                let Class::ForIn { enumeration, .. } = heap.class_mut(it)? else {
                    return Err(Fault::Corrupt.into());
                };
                enumeration.seen.add(k, hash_key)
            })?;
            if attrs.has(Attrs::ENUMERABLE) {
                return Ok(Some(self.key_for_script(k)?));
            }
        }
    }
}

/// A Property Descriptor (§6.2.6): each field present or absent. Its
/// values must be rooted by whoever holds it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Desc {
    pub(crate) value: Option<Value>,
    pub(crate) writable: Option<bool>,
    pub(crate) get: Option<Value>,
    pub(crate) set: Option<Value>,
    pub(crate) enumerable: Option<bool>,
    pub(crate) configurable: Option<bool>,
}

impl Desc {
    pub(crate) fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    pub(crate) fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.is_accessor()
            && !self.is_data()
            && self.enumerable.is_none()
            && self.configurable.is_none()
    }
}

pub(super) fn attrs_of(
    enumerable: bool,
    configurable: bool,
    writable: bool,
    accessor: bool,
) -> Attrs {
    let mut bits = 0;
    if enumerable {
        bits |= Attrs::ENUMERABLE;
    }
    if configurable {
        bits |= Attrs::CONFIGURABLE;
    }
    if accessor {
        bits |= Attrs::ACCESSOR;
    } else if writable {
        bits |= Attrs::WRITABLE;
    }
    Attrs::new(bits)
}

/// Which own keys `own_keys_list` gathers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    Strings,
    Symbols,
    All,
}

impl Engine {
    /// SameValue (§7.2.10). Each must be rooted.
    pub(crate) fn same_value(&mut self, a: Value, b: Value) -> X<bool> {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return Ok((x.is_nan() && y.is_nan())
                || (x == y && x.is_sign_negative() == y.is_sign_negative()));
        }
        self.strict_equals(a, b)
    }

    /// [[DefineOwnProperty]] (§10.1.6, ValidateAndApplyPropertyDescriptor
    /// §10.1.6.3, and §10.4.2.1 for arrays): whether it took. `o` and the
    /// descriptor's values must be rooted.
    pub(crate) fn define_property(
        &mut self,
        host: &mut dyn Host,
        o: ObjRef,
        key: Key,
        d: Desc,
    ) -> X<bool> {
        if self.is_proxy(o)? {
            return self.proxy_define(host, o, key, d);
        }
        if let Some((t, i)) = self.typed_index(o, key)? {
            return self.typed_define(host, t, i, d);
        }
        self.rooted(|e| e.define_property_rooted(host, o, key, d))
    }

    fn define_property_rooted(
        &mut self,
        host: &mut dyn Host,
        o: ObjRef,
        key: Key,
        d: Desc,
    ) -> X<bool> {
        let is_array = matches!(self.heap.class(o)?, Class::Array { .. });
        if is_array && self.is_length(key)? {
            return self.define_array_length(host, o, d);
        }
        let dense = match self.heap.class(o)? {
            Class::Array { elements, .. } => elements.len() as u32,
            _ => 0,
        };
        let in_dense = matches!(key, Key::Index(i) if i < dense);
        let current = self.own(o, key)?;
        if matches!(self.heap.class(o)?, Class::ModuleNamespace)
            && !matches!(key, Key::Prop(PropertyKey::Symbol(_)))
        {
            let Own::Data(value, _) = current else {
                return Ok(false);
            };
            if d.is_accessor()
                || d.configurable == Some(true)
                || d.enumerable == Some(false)
                || d.writable == Some(false)
            {
                return Ok(false);
            }
            return match d.value {
                None => Ok(true),
                Some(v) => self.same_value(v, value),
            };
        }
        // A string wrapper's unit is a new string: rooted while compared.
        if let Own::Data(v, _) = current {
            self.tpush(v)?;
        }
        let (value, get, set, attrs) = match current {
            Own::None => {
                if !self.heap.is_extensible(o)? {
                    return Ok(false);
                }
                if let (true, Key::Index(i)) = (is_array, key) {
                    let length = match self.heap.class(o)? {
                        Class::Array { length, .. } => *length,
                        _ => 0,
                    };
                    if i >= length && self.heap.has_fixed_length(o)? {
                        return Ok(false);
                    }
                }
                let enumerable = d.enumerable.unwrap_or(false);
                let configurable = d.configurable.unwrap_or(false);
                if d.is_accessor() {
                    (
                        Value::UNDEFINED,
                        d.get.unwrap_or(Value::UNDEFINED),
                        d.set.unwrap_or(Value::UNDEFINED),
                        attrs_of(enumerable, configurable, false, true),
                    )
                } else {
                    let writable = d.writable.unwrap_or(false);
                    (
                        d.value.unwrap_or(Value::UNDEFINED),
                        Value::UNDEFINED,
                        Value::UNDEFINED,
                        attrs_of(enumerable, configurable, writable, false),
                    )
                }
            }
            Own::Data(..) | Own::Accessor(..) if d.is_empty() => return Ok(true),
            Own::Data(cur_value, cur) => {
                let cur_enum = cur.has(Attrs::ENUMERABLE);
                let cur_conf = cur.has(Attrs::CONFIGURABLE);
                let cur_writable = cur.has(Attrs::WRITABLE);
                if !cur_conf {
                    if d.configurable == Some(true)
                        || d.enumerable.is_some_and(|e| e != cur_enum)
                        || d.is_accessor()
                    {
                        return Ok(false);
                    }
                    if !cur_writable {
                        if d.writable == Some(true) {
                            return Ok(false);
                        }
                        if let Some(v) = d.value {
                            if !self.same_value(v, cur_value)? {
                                return Ok(false);
                            }
                        }
                        return Ok(true);
                    }
                }
                let enumerable = d.enumerable.unwrap_or(cur_enum);
                let configurable = d.configurable.unwrap_or(cur_conf);
                if d.is_accessor() {
                    (
                        Value::UNDEFINED,
                        d.get.unwrap_or(Value::UNDEFINED),
                        d.set.unwrap_or(Value::UNDEFINED),
                        attrs_of(enumerable, configurable, false, true),
                    )
                } else {
                    (
                        d.value.unwrap_or(cur_value),
                        Value::UNDEFINED,
                        Value::UNDEFINED,
                        attrs_of(
                            enumerable,
                            configurable,
                            d.writable.unwrap_or(cur_writable),
                            false,
                        ),
                    )
                }
            }
            Own::Accessor(cur_get, cur_set, cur) => {
                let cur_enum = cur.has(Attrs::ENUMERABLE);
                let cur_conf = cur.has(Attrs::CONFIGURABLE);
                if !cur_conf {
                    if d.configurable == Some(true)
                        || d.enumerable.is_some_and(|e| e != cur_enum)
                        || d.is_data()
                    {
                        return Ok(false);
                    }
                    if let Some(g) = d.get {
                        if !self.same_value(g, cur_get)? {
                            return Ok(false);
                        }
                    }
                    if let Some(s) = d.set {
                        if !self.same_value(s, cur_set)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                let enumerable = d.enumerable.unwrap_or(cur_enum);
                let configurable = d.configurable.unwrap_or(cur_conf);
                if d.is_data() {
                    (
                        d.value.unwrap_or(Value::UNDEFINED),
                        Value::UNDEFINED,
                        Value::UNDEFINED,
                        attrs_of(enumerable, configurable, d.writable.unwrap_or(false), false),
                    )
                } else {
                    (
                        Value::UNDEFINED,
                        d.get.unwrap_or(cur_get),
                        d.set.unwrap_or(cur_set),
                        attrs_of(enumerable, configurable, false, true),
                    )
                }
            }
        };
        // A string wrapper's indices and length validated above are fixed:
        // a redefinition that passed changes nothing.
        if let Class::Primitive(p) = self.heap.class(o)? {
            if let Some(s) = p.string() {
                let len = self.heap.string_len(s)?;
                if matches!(key, Key::Index(i) if (i as usize) < len) || self.is_length(key)? {
                    return Ok(true);
                }
            }
        }
        if let (true, Key::Index(i)) = (is_array, key) {
            if attrs == Attrs::DEFAULT && (in_dense || matches!(current, Own::None)) {
                if self.array_put(o, i, value)? {
                    return Ok(true);
                }
                return Ok(false);
            }
            if in_dense {
                self.array_to_sparse(host, o)?;
            }
        }
        let k = self.ordinary_key(key, true)?.ok_or_else(fault)?;
        let mark = self.tpush(k.value())?;
        let r = (|| -> X<()> {
            if attrs.has(Attrs::ACCESSOR) {
                let pair = self.heap.alloc_class(None, Class::Accessor { get, set })?;
                self.heap.define_own(o, k, pair.into(), attrs)?;
                self.unmap_argument(o, key)?;
            } else if let Some((env, slot)) = self.mapped_slot(o, key)? {
                // §10.4.4.2. A non-writable redefinition snapshots the
                // live parameter when the descriptor supplies no value.
                let keep = attrs.has(Attrs::WRITABLE);
                let stored = if keep { Value::UNDEFINED } else { value };
                self.heap.define_own(o, k, stored, attrs)?;
                if let Some(v) = d.value {
                    self.heap.env_set(env, slot, v)?;
                }
                if !keep {
                    self.unmap_argument(o, key)?;
                }
            } else {
                self.heap.define_own(o, k, value, attrs)?;
            }
            if let Key::Index(i) = key {
                if let Class::Array { length, .. } = self.heap.class_mut(o)? {
                    *length = (*length).max(i + 1);
                }
            }
            Ok(())
        })();
        self.trunc(mark);
        r?;
        Ok(true)
    }

    /// ArraySetLength (§10.4.2.4) from a descriptor.
    fn define_array_length(&mut self, host: &mut dyn Host, o: ObjRef, d: Desc) -> X<bool> {
        // The new length is converted before the attributes are judged.
        let new_len = match d.value {
            Some(v) => Some(self.array_length_of(host, v)?),
            None => None,
        };
        if d.configurable == Some(true) || d.enumerable == Some(true) || d.is_accessor() {
            return Ok(false);
        }
        let fixed = self.heap.has_fixed_length(o)?;
        let ok = match new_len {
            None => {
                if d.writable == Some(true) && fixed {
                    return Ok(false);
                }
                true
            }
            Some(len) => {
                if fixed {
                    let old = match self.heap.class(o)? {
                        Class::Array { length, .. } => *length,
                        _ => return Err(fault()),
                    };
                    return Ok(len == old && d.writable != Some(true));
                }
                self.set_length_to(host, o, len)?
            }
        };
        if d.writable == Some(false) {
            self.heap.fix_length(o)?;
        }
        Ok(ok)
    }

    /// [[OwnPropertyKeys]] (§10.1.11.1): integer indices ascending, then
    /// strings, then symbols, each as added; as a new array of key values,
    /// an index as its number. Every key is the object's, so a collection
    /// while gathering keeps them, and they are rooted by the array before
    /// any script can run.
    pub(crate) fn own_keys_list(
        &mut self,
        host: &mut dyn Host,
        o: ObjRef,
        which: Keys,
    ) -> X<ObjRef> {
        if self.is_proxy(o)? {
            return self.proxy_keys(host, o, which);
        }
        // Indexed keys are charged while gathering them.
        self.charge(host, self.heap.property_count(o)?)?;
        let arr = self.new_array()?;
        let mark = self.tpush(arr.into())?;
        let r = match self.gather_keys(host, o, which) {
            Err(super::Abrupt::Term(crate::Termination::OutOfMemory)) => {
                self.heap.collect()?;
                self.gather_keys(host, o, which)
            }
            done => done,
        }
        .and_then(|keys| match self.heap.class_mut(arr)? {
            Class::Array { elements, length } => {
                *length = u32::try_from(keys.len()).map_err(|_| fault())?;
                *elements = keys;
                Ok(())
            }
            _ => Err(fault()),
        });
        self.trunc(mark);
        r?;
        Ok(arr)
    }

    fn gather_keys(&mut self, host: &mut dyn Host, o: ObjRef, which: Keys) -> X<BudgetVec<Value>> {
        let oom = |_| super::Abrupt::from(crate::Termination::OutOfMemory);
        let mut out: BudgetVec<Value> = BudgetVec::new(&self.heap.budget).map_err(oom)?;
        let mut keys: BudgetVec<PropertyKey> = BudgetVec::new(&self.heap.budget).map_err(oom)?;
        self.heap.own_keys(o, &mut keys)?;
        if matches!(self.heap.class(o)?, Class::ModuleNamespace) {
            for &k in keys.iter() {
                self.charge(host, 1)?;
                let skip = match k {
                    PropertyKey::String(_) => which == Keys::Symbols,
                    PropertyKey::Symbol(_) => which == Keys::Strings,
                };
                if !skip {
                    // Keep lexical ordering but normalize indices for
                    // the same key identity as an ordinary object.
                    let value = match k {
                        PropertyKey::String(s) => index_of(self.heap.string(s)?)
                            .map_or_else(|| k.value(), |i| Value::number(f64::from(i))),
                        _ => k.value(),
                    };
                    out.try_push(value).map_err(oom)?;
                }
            }
            return Ok(out);
        }
        if which != Keys::Symbols {
            let leading = match self.heap.class(o)? {
                Class::TypedArray(t) => t.length(&self.heap)?.unwrap_or(0),
                Class::Array { elements, .. } => elements.len(),
                Class::Primitive(v) => match v.string() {
                    Some(s) => self.heap.string_len(s)?,
                    None => 0,
                },
                _ => 0,
            };
            out.try_reserve(leading).map_err(oom)?;
            for i in 0..leading {
                self.charge(host, 1)?;
                let present = match self.heap.class(o)? {
                    Class::Array { elements, .. } => {
                        elements.get(i).is_some_and(|&v| v != Value::HOLE)
                    }
                    _ => true,
                };
                if present {
                    out.push_within_capacity(Value::number(i as f64))
                        .map_err(|_| fault())?;
                }
            }
            let mut indices: BudgetVec<u32> = BudgetVec::new(&self.heap.budget).map_err(oom)?;
            for &k in keys.iter() {
                if let PropertyKey::String(s) = k {
                    if let Some(i) = index_of(self.heap.string(s)?) {
                        indices.try_push(i).map_err(oom)?;
                    }
                }
            }
            indices.sort_unstable();
            out.try_reserve(indices.len()).map_err(oom)?;
            for &i in indices.iter() {
                out.push_within_capacity(Value::number(f64::from(i)))
                    .map_err(|_| fault())?;
            }
            // An array's and a string wrapper's `length`, an own property
            // made before any other string key.
            let has_length = match self.heap.class(o)? {
                Class::Array { .. } => true,
                Class::Primitive(v) => v.string().is_some(),
                _ => false,
            };
            if has_length {
                out.try_push(self.intr(I::Length)?).map_err(oom)?;
            }
            out.try_reserve(keys.len()).map_err(oom)?;
            for &k in keys.iter() {
                if let PropertyKey::String(s) = k {
                    if index_of(self.heap.string(s)?).is_none() {
                        out.push_within_capacity(s.into()).map_err(|_| fault())?;
                    }
                }
            }
        }
        if which != Keys::Strings {
            out.try_reserve(keys.len()).map_err(oom)?;
            for &k in keys.iter() {
                if let PropertyKey::Symbol(s) = k {
                    out.push_within_capacity(s.into()).map_err(|_| fault())?;
                }
            }
        }
        Ok(out)
    }

    /// A key value `own_keys_list` gave, as a key.
    pub(crate) fn key_from_list(v: Value) -> X<Key> {
        if let Some(n) = v.as_number() {
            return Ok(Key::Index(n as u32));
        }
        if let Some(s) = v.string() {
            return Ok(Key::Prop(PropertyKey::String(s)));
        }
        if let Some(s) = v.symbol() {
            return Ok(Key::Prop(PropertyKey::Symbol(s)));
        }
        Err(fault())
    }
}

/// Open-addressed set of canonical keys. The caller retains the key
/// lists that keep its entries live through collection.
pub(crate) struct KeySet {
    table: BudgetVec<Value>,
    len: usize,
}

impl KeySet {
    pub(super) fn new(heap: &mut Heap) -> X<Self> {
        Ok(heap.retry(|h| Ok(Self::empty(&h.budget)?))?)
    }

    fn empty(budget: &Budget) -> Result<Self, BudgetError> {
        let table = BudgetVec::filled(budget, 16, Value::HOLE)?;
        Ok(Self { table, len: 0 })
    }

    /// Called inside Heap::retry. Only the initial reservation can fail
    /// for lack of space, before any entry moves.
    pub(super) fn add(&mut self, v: Value, hash_key: [u64; 2]) -> Result<bool, Termination> {
        if self.len >= self.table.len() / 2 {
            let size = self
                .table
                .len()
                .checked_mul(2)
                .ok_or(Termination::OutOfMemory)?;
            let grown = BudgetVec::filled(self.table.budget(), size, Value::HOLE)?;
            let old = core::mem::replace(&mut self.table, grown);
            self.len = 0;
            for &key in old.iter() {
                if key != Value::HOLE {
                    self.place(key, hash_key)?;
                }
            }
        }
        self.place(v, hash_key)
    }

    fn find(&self, v: Value, hash_key: [u64; 2]) -> Result<(usize, bool), Termination> {
        let mask = self.table.len() - 1;
        let mut at = (Heap::value_hash(hash_key, v) as usize) & mask;
        for _ in 0..self.table.len() {
            let slot = *self.table.get(at).ok_or(Fault::Corrupt)?;
            if slot == v || slot == Value::HOLE {
                return Ok((at, slot == v));
            }
            at = (at + 1) & mask;
        }
        Err(Fault::Corrupt.into())
    }

    pub(super) fn contains(&self, v: Value, hash_key: [u64; 2]) -> Result<bool, Termination> {
        Ok(self.find(v, hash_key)?.1)
    }

    fn place(&mut self, v: Value, hash_key: [u64; 2]) -> Result<bool, Termination> {
        let (at, found) = self.find(v, hash_key)?;
        if !found {
            *self.table.get_mut(at).ok_or(Fault::Corrupt)? = v;
            self.len += 1;
        }
        Ok(!found)
    }
}

// Arguments exotic objects (§10.4.4). Missing arguments and earlier
// occurrences of a repeated parameter name never acquire a mapping.
impl Engine {
    pub(super) fn map_argument(&mut self, o: ObjRef, index: u32, slot: u32) -> X<()> {
        let current = self.frame()?.env.ok_or_else(fault)?;
        let Class::Arguments { env, slots, links } = self.heap.class_mut(o)? else {
            return Err(fault());
        };
        let Some(link) = slots.get_mut(index as usize) else {
            return Ok(());
        };
        if link.is_some() || env.is_some_and(|e| e != current) {
            return Err(fault());
        }
        *link = Some(slot);
        *env = Some(current);
        *links = links.checked_add(1).ok_or_else(fault)?;
        // The live value now resides in the environment. Keeping a copy
        // in the ordinary data slot would pin obsolete argument values.
        let key = self.index_atom(index, false)?.ok_or_else(fault)?;
        if !self
            .heap
            .set_own(o, PropertyKey::String(key), Value::UNDEFINED)?
        {
            return Err(fault());
        }
        Ok(())
    }

    fn mapped_slot(&self, o: ObjRef, key: Key) -> X<Option<(EnvRef, u32)>> {
        if let Key::Index(i) = key {
            if let Class::Arguments {
                env: Some(env),
                slots,
                ..
            } = self.heap.class(o)?
            {
                return Ok(slots.get(i as usize).copied().flatten().map(|s| (*env, s)));
            }
        }
        Ok(None)
    }

    fn unmap_argument(&mut self, o: ObjRef, key: Key) -> X<()> {
        if let Key::Index(i) = key {
            if let Class::Arguments { env, slots, links } = self.heap.class_mut(o)? {
                if slots.get_mut(i as usize).and_then(Option::take).is_some() {
                    *links = links.checked_sub(1).ok_or_else(fault)?;
                    if *links == 0 {
                        *env = None;
                    }
                }
            }
        }
        Ok(())
    }
}
