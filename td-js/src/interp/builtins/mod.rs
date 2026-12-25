//! The built-in library (td-js/DESIGN.md, "Built-ins") and the abstract
//! operations it shares: ToObject, GetPrototypeFromConstructor,
//! LengthOfArrayLike, ToIntegerOrInfinity, GetMethod, property
//! descriptors as objects, and the work a built-in charges as it visits
//! elements.

mod array;
mod async_iterator;
mod binary;
mod collections;
mod date;
mod dynamic;
mod error;
mod function;
mod iterator;
mod iterator_helpers;
mod json;
mod numeric;
mod object;
mod primitive;
mod promise;
mod reflect;
mod regexp;
mod set_methods;
mod string;
mod text;
mod typed;
mod unicode;
mod uri;
mod weak;

use super::props::{Desc, Key, Own};
use super::{fault, Abrupt, Engine, ErrorKind, Host, Piece, CHECK_EVERY, I, X};
use crate::heap::object::Class;
use crate::heap::PropertyKey;
use crate::value::{ObjRef, Value};

impl Engine {
    pub(crate) fn type_error(&mut self, message: &str) -> Abrupt {
        self.throw(ErrorKind::Type, &[Piece::S(message)])
    }

    /// Runs `f`, then gives back every register it rooted past the top.
    pub(crate) fn rooted<R>(&mut self, f: impl FnOnce(&mut Self) -> X<R>) -> X<R> {
        let mark = self.heap.registers_len();
        let r = f(self);
        self.trunc(mark);
        r
    }

    /// The fuel left to the slice that last ran.
    #[cfg(test)]
    pub(crate) fn fuel_left(&self) -> i64 {
        self.fuel
    }

    /// Charges a built-in's work: `units` elements, code units or steps of
    /// fuel, and the deadline and cancel flag read at least every
    /// `CHECK_EVERY` of them (td-js/DESIGN.md, "Bounded work").
    pub(crate) fn charge(&mut self, host: &mut dyn Host, units: u32) -> X<()> {
        Self::charge_work(host, &mut self.fuel, &mut self.countdown, units)
    }

    // Arithmetic holds immutable slices of the heap across the poll.
    pub(super) fn charge_work(
        host: &mut dyn Host,
        fuel: &mut i64,
        countdown: &mut u32,
        units: u32,
    ) -> X<()> {
        *fuel = fuel.saturating_sub(i64::from(units));
        let left = countdown.saturating_sub(units);
        if left == 0 {
            *countdown = CHECK_EVERY;
            Self::check_limits(host)?;
        } else {
            *countdown = left
        }
        Ok(())
    }

    /// ToObject (§7.1.18): a primitive in its wrapper.
    pub(crate) fn object_of(&mut self, v: Value) -> X<ObjRef> {
        if let Some(o) = v.object() {
            return Ok(o);
        }
        if v.is_undefined() || v.is_null() {
            return Err(self.type_error("Cannot convert undefined or null to object"));
        }
        let proto = self.proto_of_primitive(v)?;
        Ok(self.heap.alloc_class(Some(proto), Class::Primitive(v))?)
    }

    /// GetPrototypeFromConstructor (§10.1.14): `new.target`'s
    /// `prototype`, or the realm's `default` when it is no object.
    pub(crate) fn proto_from_ctor(
        &mut self,
        host: &mut dyn Host,
        new_target: Value,
        default: I,
    ) -> X<ObjRef> {
        if new_target.object().is_some() {
            let key = self.intr_key(I::Prototype)?;
            if let Some(p) = self.get(host, new_target, key)?.object() {
                return Ok(p);
            }
            // GetFunctionRealm still observes a revocation by the getter.
            let mut target = new_target;
            for _ in 0..=self.heap.counts().objects {
                self.charge(host, 1)?;
                let o = target.object().ok_or_else(fault)?;
                target = match self.heap.class(o)? {
                    Class::Proxy { target: None, .. } => {
                        return Err(self.type_error("Cannot get the realm of a revoked proxy"))
                    }
                    Class::Proxy {
                        target: Some(t), ..
                    } => (*t).into(),
                    Class::Bound { target, .. } => *target,
                    _ => return self.intr_obj(default),
                };
            }
            return Err(fault());
        }
        self.intr_obj(default)
    }

    /// The object a constructor makes: of `class`, its prototype from
    /// `new.target`, or `default` for a call.
    pub(crate) fn construct_from(
        &mut self,
        host: &mut dyn Host,
        new_target: Value,
        default: I,
        class: Class,
    ) -> X<ObjRef> {
        let proto = self.proto_from_ctor(host, new_target, default)?;
        Ok(self.heap.alloc_class(Some(proto), class)?)
    }

    /// ToIntegerOrInfinity (§7.1.5).
    pub(crate) fn integer_of(&mut self, host: &mut dyn Host, v: Value) -> X<f64> {
        let n = self.number_of(host, v)?;
        if n.is_nan() {
            return Ok(0.0);
        }
        if n.is_infinite() {
            return Ok(n);
        }
        Ok(td_math::f64::trunc(n) + 0.0)
    }

    /// LengthOfArrayLike (§7.3.19): ToLength of `length`.
    pub(crate) fn length_of(&mut self, host: &mut dyn Host, o: Value) -> X<f64> {
        let key = self.intr_key(I::Length)?;
        let v = self.get(host, o, key)?;
        // A getter's fresh object is held only here while ToPrimitive
        // looks up and calls its methods, each of which may collect.
        let mark = self.tpush(v)?;
        let n = self.integer_of(host, v);
        self.trunc(mark);
        Ok(n?.clamp(0.0, 9_007_199_254_740_991.0))
    }

    /// The key of a well-known symbol.
    pub(crate) fn sym_key(&self, i: I) -> X<Key> {
        let s = self.intr(i)?.symbol().ok_or_else(fault)?;
        Ok(Key::Prop(PropertyKey::Symbol(s)))
    }

    /// GetMethod (§7.3.11): `None` for undefined or null, a TypeError for
    /// anything else not callable. `v` must be rooted.
    pub(crate) fn get_method(
        &mut self,
        host: &mut dyn Host,
        v: Value,
        key: Key,
    ) -> X<Option<Value>> {
        let f = self.get(host, v, key)?;
        if f.is_undefined() || f.is_null() {
            return Ok(None);
        }
        if !self.callable(f)? {
            return Err(self.throw(
                ErrorKind::Type,
                &[Piece::V(f), Piece::S(" is not a function")],
            ));
        }
        Ok(Some(f))
    }

    /// ToPropertyDescriptor (§6.2.6.5); the fields' values are rooted on
    /// the register stack, so the caller wraps this in `rooted`.
    pub(crate) fn desc_of(&mut self, host: &mut dyn Host, v: Value) -> X<Desc> {
        let Some(o) = v.object() else {
            return Err(self.throw(
                ErrorKind::Type,
                &[
                    Piece::S("Property description must be an object: "),
                    Piece::V(v),
                ],
            ));
        };
        let mut d = Desc::default();
        let mut field = |e: &mut Self, name: I| -> X<Option<Value>> {
            let key = e.intr_key(name)?;
            if !e.has(host, o, key)? {
                return Ok(None);
            }
            let v = e.get(host, o.into(), key)?;
            e.tpush(v)?;
            Ok(Some(v))
        };
        if let Some(x) = field(self, I::Enumerable)? {
            d.enumerable = Some(self.truthy(x)?);
        }
        if let Some(x) = field(self, I::Configurable)? {
            d.configurable = Some(self.truthy(x)?);
        }
        d.value = field(self, I::Value)?;
        if let Some(x) = field(self, I::Writable)? {
            d.writable = Some(self.truthy(x)?);
        }
        // Each accessor is judged as soon as it is read (§6.2.6.5).
        for name in [I::Get, I::Set] {
            let f = field(self, name)?;
            if let Some(f) = f {
                if !f.is_undefined() && !self.callable(f)? {
                    return Err(self.throw(
                        ErrorKind::Type,
                        &[
                            Piece::S("Getter or setter must be a function: "),
                            Piece::V(f),
                        ],
                    ));
                }
            }
            if name == I::Get {
                d.get = f;
            } else {
                d.set = f;
            }
        }
        if d.is_accessor() && d.is_data() {
            return Err(self.type_error(
                "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute",
            ));
        }
        Ok(d)
    }

    /// FromPropertyDescriptor (§6.2.6.4) of an own property as found.
    pub(crate) fn desc_object(&mut self, host: &mut dyn Host, own: Own) -> X<Value> {
        let Some(d) = own.descriptor() else {
            return Ok(Value::UNDEFINED);
        };
        self.rooted(|e| {
            e.root_own(&own)?;
            e.descriptor_object(host, d)
        })
    }

    pub(super) fn descriptor_object(&mut self, host: &mut dyn Host, d: Desc) -> X<Value> {
        self.rooted(|e| {
            let o = e.heap.alloc_object(Some(e.intr_obj(I::ObjectProto)?))?;
            e.tpush(o.into())?;
            for (name, v) in [
                (I::Value, d.value),
                (I::Writable, d.writable.map(Value::bool)),
                (I::Get, d.get),
                (I::Set, d.set),
                (I::Enumerable, d.enumerable.map(Value::bool)),
                (I::Configurable, d.configurable.map(Value::bool)),
            ] {
                if let Some(v) = v {
                    e.define_data(host, o.into(), e.intr_key(name)?, v)?;
                }
            }
            Ok(o.into())
        })
    }

    /// A new array holding `values` in order. The values must be rooted.
    pub(crate) fn array_of(&mut self, values: &[Value]) -> X<ObjRef> {
        let arr = self.new_array()?;
        self.rooted(|e| {
            e.tpush(arr.into())?;
            for &v in values {
                e.array_append(arr, v)?;
            }
            Ok(arr)
        })
    }

    /// A key value `own_keys_list` gave, as script sees it: an index as
    /// its string.
    pub(crate) fn key_for_script(&mut self, v: Value) -> X<Value> {
        match v.as_number() {
            Some(n) => Ok(self.number_string(n)?.into()),
            None => Ok(v),
        }
    }

    /// The `i`th element of an array the engine made, never a hole.
    pub(crate) fn element(&self, arr: ObjRef, i: u32) -> X<Value> {
        match self.heap.class(arr)? {
            Class::Array { elements, .. } => elements.get(i as usize).copied().ok_or_else(fault),
            _ => Err(fault()),
        }
    }

    pub(crate) fn elements_len(&self, arr: ObjRef) -> X<u32> {
        match self.heap.class(arr)? {
            Class::Array { elements, .. } => u32::try_from(elements.len()).map_err(|_| fault()),
            _ => Err(fault()),
        }
    }
}
