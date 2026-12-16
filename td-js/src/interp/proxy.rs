//! Proxy exotic objects (§10.5, §28.2). Capture both slots before the
//! handler lookup: even the lookup itself can revoke the proxy.
use super::natives::Args;
use super::props::{attrs_of, Desc, KeySet, Keys, Own};
use super::{
    fault, Abrupt, Attrs, Class, Engine, ErrorKind, Host, Key, Native, ObjRef, Piece, PropertyKey,
    Value, I, MAX_NATIVE_DEPTH, X,
};
use crate::heap::Edge;

impl Engine {
    pub(super) fn proxy_builtin(&mut self, h: &mut dyn Host, n: Native, a: &Args) -> X<Value> {
        if n == Native::ProxyRevoke {
            let revoker = a.callee.object().ok_or_else(fault)?;
            let Class::Revoker(slot) = self.heap.class_mut(revoker)? else {
                return Err(fault());
            };
            if let Some(p) = slot.take() {
                let Class::Proxy {
                    target, handler, ..
                } = self.heap.class_mut(p)?
                else {
                    return Err(fault());
                };
                *target = None;
                *handler = None;
            }
            return Ok(Value::UNDEFINED);
        }
        if n == Native::ProxyCtor && a.new_target.is_undefined() {
            return Err(self.type_error("Proxy requires new"));
        }
        let t = self.arg(a, 0)?;
        let (Some(target), Some(handler)) = (t.object(), self.arg(a, 1)?.object()) else {
            return Err(self.type_error("Proxy target and handler must be objects"));
        };
        let class = Class::Proxy {
            target: Some(target),
            handler: Some(handler),
            callable: self.callable(t)?,
            constructible: self.constructor(h, t)?,
        };
        let proxy = self.heap.alloc_class(None, class)?;
        if n == Native::ProxyCtor {
            return Ok(proxy.into());
        }
        self.rooted(|e| {
            e.tpush(proxy.into())?;
            let f = e.heap.alloc_class(
                Some(e.intr_obj(I::FunctionProto)?),
                Class::Revoker(Some(proxy)),
            )?;
            e.tpush(f.into())?;
            e.name_native(f, Native::ProxyRevoke)?;
            let o = e.heap.alloc_object(Some(e.intr_obj(I::ObjectProto)?))?;
            e.tpush(o.into())?;
            for (name, v) in [("proxy", proxy), ("revoke", f)] {
                let k = PropertyKey::String(e.heap.intern_str(name)?);
                e.heap.define_own(o, k, v.into(), Attrs::DEFAULT)?;
            }
            Ok(o.into())
        })
    }

    pub(super) fn is_proxy(&self, o: ObjRef) -> X<bool> {
        Ok(matches!(self.heap.class(o)?, Class::Proxy { .. }))
    }

    pub(super) fn proxy_trap(
        &mut self,
        h: &mut dyn Host,
        proxy: ObjRef,
        name: &'static str,
    ) -> X<(ObjRef, ObjRef, Option<Value>)> {
        let Class::Proxy {
            target: Some(t),
            handler: Some(handler),
            ..
        } = *self.heap.class(proxy)?
        else {
            return Err(self.type_error("Cannot perform operation on a revoked proxy"));
        };
        self.tpush(t.into())?;
        self.tpush(handler.into())?;
        let atom = self.heap.intern_str(name)?;
        self.tpush(atom.into())?;
        let trap = self.get_method(h, handler.into(), Key::Prop(PropertyKey::String(atom)))?;
        if let Some(f) = trap {
            self.tpush(f)?;
        }
        Ok((t, handler, trap))
    }

    pub(super) fn recursion_error(&mut self) -> Abrupt {
        self.throw(ErrorKind::Range, &[Piece::S("too much recursion")])
    }

    fn invariant(&mut self) -> Abrupt {
        self.type_error("Proxy trap result is inconsistent with the target")
    }

    // Forwarding and invariant checks can recurse even without calling JS.
    fn trapped<R>(
        &mut self,
        h: &mut dyn Host,
        p: ObjRef,
        name: &'static str,
        key: Option<Key>,
        f: impl FnOnce(&mut Self, &mut dyn Host, ObjRef, Value, Option<Value>) -> X<R>,
    ) -> X<R> {
        const COST: u32 = 4;
        if self.native_depth > MAX_NATIVE_DEPTH - COST {
            return Err(self.recursion_error());
        }
        self.native_depth += COST;
        let result = self.rooted(|e| {
            if let Some(k) = key {
                e.tpush(Self::key_value(k))?;
            }
            e.charge(h, 1)?;
            let (target, handler, trap) = e.proxy_trap(h, p, name)?;
            f(e, h, target, handler.into(), trap)
        });
        self.native_depth -= COST;
        result
    }

    pub(super) fn get_prototype(&mut self, h: &mut dyn Host, o: ObjRef) -> X<Option<ObjRef>> {
        if !self.is_proxy(o)? {
            return Ok(self.heap.proto(o)?);
        }
        self.trapped(h, o, "getPrototypeOf", None, |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.get_prototype(h, t);
            };
            let v = e.call(h, f, handler, &[t.into()])?;
            e.tpush(v)?;
            let proto = e.proto_arg(v)?;
            if !e.extensible(h, t)? && e.get_prototype(h, t)? != proto {
                return Err(e.invariant());
            }
            Ok(proto)
        })
    }

    pub(super) fn proxy_set_proto(
        &mut self,
        h: &mut dyn Host,
        o: ObjRef,
        proto: Option<ObjRef>,
    ) -> X<bool> {
        self.trapped(h, o, "setPrototypeOf", None, |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.set_prototype(h, t, proto);
            };
            let v = e.call(
                h,
                f,
                handler,
                &[t.into(), proto.map_or(Value::NULL, Value::from)],
            )?;
            let ok = e.truthy(v)?;
            if ok && !e.extensible(h, t)? && e.get_prototype(h, t)? != proto {
                return Err(e.invariant());
            }
            Ok(ok)
        })
    }

    pub(super) fn extensible(&mut self, h: &mut dyn Host, o: ObjRef) -> X<bool> {
        if !self.is_proxy(o)? {
            return Ok(self.heap.is_extensible(o)?);
        }
        self.trapped(h, o, "isExtensible", None, |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.extensible(h, t);
            };
            let v = e.call(h, f, handler, &[t.into()])?;
            let result = e.truthy(v)?;
            if result != e.extensible(h, t)? {
                return Err(e.invariant());
            }
            Ok(result)
        })
    }

    pub(super) fn prevent_extensions(&mut self, h: &mut dyn Host, o: ObjRef) -> X<bool> {
        if !self.is_proxy(o)? {
            if let Class::TypedArray(t) = self.heap.class(o)? {
                if self.heap.buffer(t.view.buffer)?.max.is_some() {
                    return Ok(false);
                }
            }
            self.heap.prevent_extensions(o)?;
            return Ok(true);
        }
        self.trapped(h, o, "preventExtensions", None, |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.prevent_extensions(h, t);
            };
            let v = e.call(h, f, handler, &[t.into()])?;
            let ok = e.truthy(v)?;
            if ok && e.extensible(h, t)? {
                return Err(e.invariant());
            }
            Ok(ok)
        })
    }

    pub(super) fn prototype_contains(
        &mut self,
        h: &mut dyn Host,
        mut o: ObjRef,
        wanted: ObjRef,
    ) -> X<bool> {
        self.rooted(|e| {
            e.tpush(wanted.into())?;
            let slot = e.tpush(o.into())?;
            for _ in 0..=e.heap.counts().objects {
                e.charge(h, 1)?;
                let Some(p) = e.get_prototype(h, o)? else {
                    return Ok(false);
                };
                if p == wanted {
                    return Ok(true);
                }
                e.set_abs(slot, p.into())?;
                o = p;
            }
            Err(e.recursion_error())
        })
    }

    pub(super) fn proxy_get(
        &mut self,
        h: &mut dyn Host,
        p: ObjRef,
        k: Key,
        receiver: Value,
    ) -> X<Value> {
        self.trapped(h, p, "get", Some(k), |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.get_from(h, t.into(), k, receiver);
            };
            let key = e.key_for_script(Self::key_value(k))?;
            let value = e.call(h, f, handler, &[t.into(), key, receiver])?;
            e.tpush(value)?;
            e.check_value(h, t, k, value, false)?;
            Ok(value)
        })
    }

    pub(super) fn proxy_set(
        &mut self,
        h: &mut dyn Host,
        p: ObjRef,
        k: Key,
        v: Value,
        receiver: Value,
    ) -> X<bool> {
        self.trapped(h, p, "set", Some(k), |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.set_from(h, t.into(), k, v, receiver);
            };
            let key = e.key_for_script(Self::key_value(k))?;
            let result = e.call(h, f, handler, &[t.into(), key, v, receiver])?;
            let ok = e.truthy(result)?;
            if ok {
                e.check_value(h, t, k, v, true)?;
            }
            Ok(ok)
        })
    }

    fn check_value(&mut self, h: &mut dyn Host, t: ObjRef, k: Key, v: Value, write: bool) -> X<()> {
        match self.get_own_property(h, t, k)? {
            Own::Data(x, a) if !a.has(Attrs::CONFIGURABLE) && !a.has(Attrs::WRITABLE) => {
                self.tpush(x)?;
                if !self.same_value(x, v)? {
                    return Err(self.invariant());
                }
            }
            Own::Accessor(g, s, a)
                if !a.has(Attrs::CONFIGURABLE)
                    && ((write && s.is_undefined())
                        || (!write && g.is_undefined() && !v.is_undefined())) =>
            {
                return Err(self.invariant())
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn proxy_presence(
        &mut self,
        h: &mut dyn Host,
        p: ObjRef,
        k: Key,
        delete: bool,
    ) -> X<bool> {
        self.trapped(
            h,
            p,
            if delete { "deleteProperty" } else { "has" },
            Some(k),
            |e, h, t, handler, trap| {
                let Some(f) = trap else {
                    return if delete {
                        e.delete(h, t.into(), k, false)
                    } else {
                        e.has(h, t, k)
                    };
                };
                let key = e.key_for_script(Self::key_value(k))?;
                let v = e.call(h, f, handler, &[t.into(), key])?;
                let result = e.truthy(v)?;
                if result == delete {
                    let own = e.get_own_property(h, t, k)?;
                    e.check_absent(h, t, own)?;
                }
                Ok(result)
            },
        )
    }

    fn check_absent(&mut self, h: &mut dyn Host, t: ObjRef, own: Own) -> X<()> {
        if let Own::Data(_, a) | Own::Accessor(_, _, a) = own {
            if !a.has(Attrs::CONFIGURABLE) || !self.extensible(h, t)? {
                return Err(self.invariant());
            }
        }
        Ok(())
    }

    // A nested proxy may supply two fresh accessors. Pin both before
    // growing the register stack for either.
    pub(super) fn root_own(&mut self, own: &Own) -> X<()> {
        match *own {
            Own::None => {}
            Own::Data(v, _) => {
                self.tpush(v)?;
            }
            Own::Accessor(g, s, _) => {
                self.heap
                    .pinned(&[Edge::Value(s)], |heap| heap.push_register(g))?;
                self.tpush(s)?;
            }
        }
        Ok(())
    }

    pub(super) fn get_own_property(&mut self, h: &mut dyn Host, o: ObjRef, k: Key) -> X<Own> {
        if !self.is_proxy(o)? {
            return self.own(o, k);
        }
        self.trapped(
            h,
            o,
            "getOwnPropertyDescriptor",
            Some(k),
            |e, h, t, handler, trap| {
                let Some(f) = trap else {
                    return e.get_own_property(h, t, k);
                };
                let key = e.key_for_script(Self::key_value(k))?;
                let result = e.call(h, f, handler, &[t.into(), key])?;
                if !result.is_undefined() && result.object().is_none() {
                    return Err(e.invariant());
                }
                e.tpush(result)?;
                let current = e.get_own_property(h, t, k)?;
                if result.is_undefined() {
                    e.check_absent(h, t, current)?;
                    return Ok(Own::None);
                }
                e.root_own(&current)?;
                let extensible = e.extensible(h, t)?;
                let d = e.desc_of(h, result)?;
                let a = attrs_of(
                    d.enumerable.unwrap_or(false),
                    d.configurable.unwrap_or(false),
                    d.writable.unwrap_or(false),
                    d.is_accessor(),
                );
                let own = if d.is_accessor() {
                    Own::Accessor(
                        d.get.unwrap_or(Value::UNDEFINED),
                        d.set.unwrap_or(Value::UNDEFINED),
                        a,
                    )
                } else {
                    Own::Data(d.value.unwrap_or(Value::UNDEFINED), a)
                };
                e.check_descriptor(current, extensible, own.descriptor().ok_or_else(fault)?)?;
                Ok(own)
            },
        )
    }

    pub(super) fn proxy_define(&mut self, h: &mut dyn Host, o: ObjRef, k: Key, d: Desc) -> X<bool> {
        self.trapped(h, o, "defineProperty", Some(k), |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.define_property(h, t, k, d);
            };
            let key = e.key_for_script(Self::key_value(k))?;
            e.tpush(key)?;
            let obj = e.descriptor_object(h, d)?;
            let result = e.call(h, f, handler, &[t.into(), key, obj])?;
            if !e.truthy(result)? {
                return Ok(false);
            }
            let current = e.get_own_property(h, t, k)?;
            e.root_own(&current)?;
            let extensible = e.extensible(h, t)?;
            e.check_descriptor(current, extensible, d)?;
            Ok(true)
        })
    }

    // Both traps must report changes compatible with the *post-trap*
    // target and cannot claim a new restriction the target lacks.
    fn check_descriptor(&mut self, current: Own, extensible: bool, d: Desc) -> X<()> {
        let attrs = match current {
            Own::None => {
                return if extensible && d.configurable != Some(false) {
                    Ok(())
                } else {
                    Err(self.invariant())
                }
            }
            Own::Data(_, a) | Own::Accessor(_, _, a) => a,
        };
        if attrs.has(Attrs::CONFIGURABLE) {
            return if d.configurable == Some(false) {
                Err(self.invariant())
            } else {
                Ok(())
            };
        }
        if d.configurable == Some(true)
            || d.enumerable
                .is_some_and(|b| b != attrs.has(Attrs::ENUMERABLE))
        {
            return Err(self.invariant());
        }
        match current {
            Own::Data(x, _) => {
                let writable = attrs.has(Attrs::WRITABLE);
                if d.is_accessor() || d.writable.is_some_and(|w| w != writable) {
                    return Err(self.invariant());
                }
                if let Some(v) = d.value {
                    if !writable && !self.same_value(x, v)? {
                        return Err(self.invariant());
                    }
                }
            }
            Own::Accessor(g, s, _) => {
                if d.is_data() || d.get.is_some_and(|f| f != g) || d.set.is_some_and(|f| f != s) {
                    return Err(self.invariant());
                }
            }
            Own::None => return Err(fault()),
        }
        Ok(())
    }

    pub(super) fn proxy_keys(&mut self, h: &mut dyn Host, o: ObjRef, which: Keys) -> X<ObjRef> {
        self.trapped(h, o, "ownKeys", None, |e, h, t, handler, trap| {
            let Some(f) = trap else {
                return e.own_keys_list(h, t, which);
            };
            let list = e.call(h, f, handler, &[t.into()])?;
            if list.object().is_none() {
                return Err(e.type_error("Proxy ownKeys must return an object"));
            }
            e.tpush(list)?;
            let len = e.length_of(h, list)? as u64;
            let keys = e.new_array()?;
            e.tpush(keys.into())?;
            for i in 0..len {
                let raw = e.read_item(h, list, i)?;
                if raw.symbol().is_none() && raw.string().is_none() {
                    return Err(e.type_error("Invalid proxy key"));
                }
                e.rooted(|e| {
                    e.tpush(raw)?;
                    let key = Self::key_value(e.key_of(h, raw, true)?);
                    e.tpush(key)?;
                    e.array_append(keys, key)
                })?;
            }
            // Test duplicates only after reading the entire list.
            let mut set = KeySet::new(&mut e.heap)?;
            for i in 0..e.elements_len(keys)? {
                e.charge(h, 1)?;
                let key = e.element(keys, i)?;
                if !e.heap.retry(|heap| set.add(key, heap.hash_key))? {
                    return Err(e.type_error("Duplicate proxy key"));
                }
            }
            let extensible = e.extensible(h, t)?;
            let target_keys = e.own_keys_list(h, t, Keys::All)?;
            e.tpush(target_keys.into())?;
            let mut valid = extensible || e.elements_len(target_keys)? == e.elements_len(keys)?;
            for i in 0..e.elements_len(target_keys)? {
                e.charge(h, 1)?;
                let raw = e.element(target_keys, i)?;
                let fixed = match e.get_own_property(h, t, Self::key_from_list(raw)?)? {
                    Own::None => false,
                    Own::Data(_, a) | Own::Accessor(_, _, a) => !a.has(Attrs::CONFIGURABLE),
                };
                if (fixed || !extensible) && !set.contains(raw, e.heap.hash_key)? {
                    valid = false;
                }
            }
            if !valid {
                return Err(e.invariant());
            }
            if which != Keys::All {
                e.charge(h, e.elements_len(keys)?)?;
                let Class::Array { elements, length } = e.heap.class_mut(keys)? else {
                    return Err(fault());
                };
                let mut kept = 0;
                for i in 0..elements.len() {
                    let k = *elements.get(i).ok_or_else(fault)?;
                    if k.symbol().is_some() == (which == Keys::Symbols) {
                        *elements.get_mut(kept).ok_or_else(fault)? = k;
                        kept += 1;
                    }
                }
                elements.truncate(kept);
                *length = kept as u32;
            }
            Ok(keys)
        })
    }
}
