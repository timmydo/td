//! Object (§20.1): the constructor, its statics and `Object.prototype`,
//! with Annex B's `__proto__` and `__defineGetter__` family (§B.2.2).

use super::super::natives::{Args, Native};
use super::super::props::{Desc, Key, Keys, Own};
use super::super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use crate::heap::object::Class;
use crate::heap::Attrs;
use crate::value::{ObjRef, Value};
use td_alloc::BudgetVec;

/// What EnumerableOwnProperties (§7.3.23) gives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Keys,
    Values,
    Entries,
}

/// SetIntegrityLevel's and TestIntegrityLevel's levels (§7.3.15).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Sealed,
    Frozen,
}

impl Engine {
    pub(crate) fn object_builtin(&mut self, host: &mut dyn Host, n: Native, a: &Args) -> X<Value> {
        let a0 = self.arg(a, 0)?;
        let a1 = self.arg(a, 1)?;
        match n {
            Native::ObjectCtor => {
                if !a.new_target.is_undefined() && a.new_target != a.callee {
                    let o =
                        self.construct_from(host, a.new_target, I::ObjectProto, Class::Ordinary)?;
                    return Ok(o.into());
                }
                if a0.is_undefined() || a0.is_null() {
                    let proto = self.intr_obj(I::ObjectProto)?;
                    return Ok(self.heap.alloc_object(Some(proto))?.into());
                }
                Ok(self.object_of(a0)?.into())
            }
            Native::ObjectAssign => self.object_assign(host, a),
            Native::ObjectCreate => {
                let proto = match (a0.object(), a0.is_null()) {
                    (Some(p), _) => Some(p),
                    (None, true) => None,
                    _ => {
                        return Err(self.throw(
                            ErrorKind::Type,
                            &[
                                Piece::S("Object prototype may only be an Object or null: "),
                                Piece::V(a0),
                            ],
                        ))
                    }
                };
                let o = self.heap.alloc_object(proto)?;
                if a1.is_undefined() {
                    return Ok(o.into());
                }
                self.rooted(|e| {
                    e.tpush(o.into())?;
                    e.define_properties(host, o, a1)?;
                    Ok(o.into())
                })
            }
            Native::ObjectDefineProperty => {
                let o = self.require_object(a0)?;
                let a2 = self.arg(a, 2)?;
                self.rooted(|e| {
                    let key = e.key_of(host, a1, true)?;
                    e.tpush(Engine::key_value(key))?;
                    let d = e.desc_of(host, a2)?;
                    if !e.define_property(host, o, key, d)? {
                        return Err(e.redefine_error(key));
                    }
                    Ok(o.into())
                })
            }
            Native::ObjectDefineProperties => {
                let o = self.require_object(a0)?;
                self.define_properties(host, o, a1)?;
                Ok(o.into())
            }
            Native::ObjectEntries => self.enumerable_own(host, a0, Kind::Entries),
            Native::ObjectKeys => self.enumerable_own(host, a0, Kind::Keys),
            Native::ObjectValues => self.enumerable_own(host, a0, Kind::Values),
            Native::ObjectFreeze | Native::ObjectSeal => {
                let Some(o) = a0.object() else {
                    return Ok(a0);
                };
                let level = if n == Native::ObjectFreeze {
                    Level::Frozen
                } else {
                    Level::Sealed
                };
                if !self.set_integrity(host, o, level)? {
                    return Err(self.type_error("Cannot freeze or seal the object"));
                }
                Ok(a0)
            }
            Native::ObjectPreventExtensions => {
                if let Some(o) = a0.object() {
                    if !self.prevent_extensions(host, o)? {
                        return Err(self.type_error("Cannot prevent extensions"));
                    }
                }
                Ok(a0)
            }
            Native::ObjectIsFrozen | Native::ObjectIsSealed => {
                let Some(o) = a0.object() else {
                    return Ok(Value::TRUE);
                };
                let level = if n == Native::ObjectIsFrozen {
                    Level::Frozen
                } else {
                    Level::Sealed
                };
                Ok(Value::bool(self.test_integrity(host, o, level)?))
            }
            Native::ObjectIsExtensible => Ok(Value::bool(match a0.object() {
                Some(o) => self.extensible(host, o)?,
                None => false,
            })),
            Native::ObjectGetOwnPropertyDescriptor => {
                let o = self.object_of(a0)?;
                self.rooted(|e| {
                    e.tpush(o.into())?;
                    let key = e.key_of(host, a1, false)?;
                    let own = e.get_own_property(host, o, key)?;
                    e.desc_object(host, own)
                })
            }
            Native::ObjectGetOwnPropertyDescriptors => {
                let o = self.object_of(a0)?;
                self.rooted(|e| {
                    e.tpush(o.into())?;
                    let keys = e.own_keys_list(host, o, Keys::All)?;
                    e.tpush(keys.into())?;
                    let proto = e.intr_obj(I::ObjectProto)?;
                    let out = e.heap.alloc_object(Some(proto))?;
                    e.tpush(out.into())?;
                    for i in 0..e.elements_len(keys)? {
                        e.charge(host, 1)?;
                        let key = Engine::key_from_list(e.element(keys, i)?)?;
                        let own = e.get_own_property(host, o, key)?;
                        let d = e.desc_object(host, own)?;
                        if !d.is_undefined() {
                            let at = e.tpush(d)?;
                            e.define_data(host, out.into(), key, d)?;
                            e.trunc(at);
                        }
                    }
                    Ok(out.into())
                })
            }
            Native::ObjectGetOwnPropertyNames | Native::ObjectGetOwnPropertySymbols => {
                let o = self.object_of(a0)?;
                let which = if n == Native::ObjectGetOwnPropertyNames {
                    Keys::Strings
                } else {
                    Keys::Symbols
                };
                self.script_keys(host, o, which)
            }
            Native::ObjectGetPrototypeOf => {
                let o = self.object_of(a0)?;
                Ok(self
                    .get_prototype(host, o)?
                    .map_or(Value::NULL, Value::from))
            }
            Native::ObjectSetPrototypeOf => {
                if a0.is_undefined() || a0.is_null() {
                    return Err(
                        self.type_error("Object.setPrototypeOf called on null or undefined")
                    );
                }
                let proto = self.proto_arg(a1)?;
                let Some(o) = a0.object() else {
                    return Ok(a0);
                };
                if !self.set_prototype(host, o, proto)? {
                    return Err(self.type_error("Cannot set the prototype of this object"));
                }
                Ok(a0)
            }
            Native::ObjectHasOwn => {
                let o = self.object_of(a0)?;
                self.rooted(|e| {
                    e.tpush(o.into())?;
                    let key = e.key_of(host, a1, false)?;
                    Ok(Value::bool(!matches!(
                        e.get_own_property(host, o, key)?,
                        Own::None
                    )))
                })
            }
            Native::ObjectIs => Ok(Value::bool(self.same_value(a0, a1)?)),
            Native::ObjectHasOwnProperty | Native::ObjectPropertyIsEnumerable => self.rooted(|e| {
                let key = e.key_of(host, a0, false)?;
                e.tpush(Engine::key_value(key))?;
                let o = e.object_of(a.this)?;
                e.tpush(o.into())?;
                Ok(Value::bool(match e.get_own_property(host, o, key)? {
                    Own::None => false,
                    Own::Data(_, attrs) | Own::Accessor(_, _, attrs) => {
                        n == Native::ObjectHasOwnProperty || attrs.has(Attrs::ENUMERABLE)
                    }
                }))
            }),
            Native::ObjectIsPrototypeOf => {
                let Some(v) = a0.object() else {
                    return Ok(Value::FALSE);
                };
                let o = self.object_of(a.this)?;
                Ok(Value::bool(self.prototype_contains(host, v, o)?))
            }
            Native::ObjectToLocaleString => {
                let key = self.intr_key(I::ToString)?;
                let f = self.get(host, a.this, key)?;
                if !self.callable(f)? {
                    return Err(self.throw(
                        ErrorKind::Type,
                        &[Piece::V(f), Piece::S(" is not a function")],
                    ));
                }
                self.call(host, f, a.this, &[])
            }
            Native::ObjectToString => self.object_to_string(host, a.this),
            Native::ObjectValueOf => Ok(self.object_of(a.this)?.into()),
            Native::ObjectProtoGet => {
                let o = self.object_of(a.this)?;
                Ok(self
                    .get_prototype(host, o)?
                    .map_or(Value::NULL, Value::from))
            }
            Native::ObjectProtoSet => {
                if a.this.is_undefined() || a.this.is_null() {
                    return Err(
                        self.type_error("Object.prototype.__proto__ called on null or undefined")
                    );
                }
                let proto = match (a0.object(), a0.is_null()) {
                    (Some(p), _) => Some(p),
                    (None, true) => None,
                    _ => return Ok(Value::UNDEFINED),
                };
                let Some(o) = a.this.object() else {
                    return Ok(Value::UNDEFINED);
                };
                if !self.set_prototype(host, o, proto)? {
                    return Err(self.type_error("Cannot set the prototype of this object"));
                }
                Ok(Value::UNDEFINED)
            }
            Native::ObjectDefineGetter | Native::ObjectDefineSetter => {
                let o = self.object_of(a.this)?;
                self.rooted(|e| {
                    e.tpush(o.into())?;
                    if !e.callable(a1)? {
                        return Err(e.type_error(if n == Native::ObjectDefineGetter {
                            "Object.prototype.__defineGetter__: Expecting function"
                        } else {
                            "Object.prototype.__defineSetter__: Expecting function"
                        }));
                    }
                    let key = e.key_of(host, a0, true)?;
                    e.tpush(Engine::key_value(key))?;
                    let mut d = Desc {
                        enumerable: Some(true),
                        configurable: Some(true),
                        ..Desc::default()
                    };
                    if n == Native::ObjectDefineGetter {
                        d.get = Some(a1);
                    } else {
                        d.set = Some(a1);
                    }
                    if !e.define_property(host, o, key, d)? {
                        return Err(e.redefine_error(key));
                    }
                    Ok(Value::UNDEFINED)
                })
            }
            Native::ObjectLookupGetter | Native::ObjectLookupSetter => {
                let o = self.object_of(a.this)?;
                self.rooted(|e| {
                    e.tpush(o.into())?;
                    let key = e.key_of(host, a0, false)?;
                    e.tpush(Self::key_value(key))?;
                    let slot = e.tpush(o.into())?;
                    let mut at = o;
                    for _ in 0..=e.heap.counts().objects {
                        e.charge(host, 1)?;
                        match e.get_own_property(host, at, key)? {
                            Own::Accessor(g, s, _) => {
                                return Ok(if n == Native::ObjectLookupGetter {
                                    g
                                } else {
                                    s
                                })
                            }
                            Own::Data(..) => return Ok(Value::UNDEFINED),
                            Own::None => match e.get_prototype(host, at)? {
                                Some(p) => {
                                    e.set_abs(slot, p.into())?;
                                    at = p;
                                }
                                None => return Ok(Value::UNDEFINED),
                            },
                        }
                    }
                    Err(e.recursion_error())
                })
            }
            _ => Err(fault()),
        }
    }

    fn require_object(&mut self, v: Value) -> X<ObjRef> {
        match v.object() {
            Some(o) => Ok(o),
            None => Err(self.throw(
                ErrorKind::Type,
                &[Piece::S("Object.defineProperty called on non-object")],
            )),
        }
    }

    /// Script-visible property keys always use strings for indices.
    pub(super) fn script_keys(&mut self, host: &mut dyn Host, o: ObjRef, which: Keys) -> X<Value> {
        self.rooted(|e| {
            e.tpush(o.into())?;
            let keys = e.own_keys_list(host, o, which)?;
            e.tpush(keys.into())?;
            for i in 0..e.elements_len(keys)? {
                e.charge(host, 1)?;
                let k = e.element(keys, i)?;
                let v = e.key_for_script(k)?;
                let Class::Array { elements, .. } = e.heap.class_mut(keys)? else {
                    return Err(fault());
                };
                *elements.get_mut(i as usize).ok_or_else(fault)? = v;
            }
            Ok(keys.into())
        })
    }

    pub(crate) fn proto_arg(&mut self, v: Value) -> X<Option<ObjRef>> {
        match (v.object(), v.is_null()) {
            (Some(p), _) => Ok(Some(p)),
            (None, true) => Ok(None),
            _ => Err(self.throw(
                ErrorKind::Type,
                &[
                    Piece::S("Object prototype may only be an Object or null: "),
                    Piece::V(v),
                ],
            )),
        }
    }

    pub(crate) fn redefine_error(&mut self, key: Key) -> super::super::Abrupt {
        self.throw(
            ErrorKind::Type,
            &[
                Piece::S("Cannot redefine property: "),
                Piece::V(Engine::key_value(key)),
            ],
        )
    }

    /// OrdinarySetPrototypeOf (§10.1.2.1), with `Object.prototype`'s
    /// immutable prototype (§10.4.7): whether it took.
    pub(crate) fn set_prototype(
        &mut self,
        host: &mut dyn Host,
        o: ObjRef,
        proto: Option<ObjRef>,
    ) -> X<bool> {
        if self.is_proxy(o)? {
            return self.proxy_set_proto(host, o, proto);
        }
        let current = self.heap.proto(o)?;
        if current == proto {
            return Ok(true);
        }
        if !self.extensible(host, o)? || o == self.intr_obj(I::ObjectProto)? {
            return Ok(false);
        }
        let mut at = proto;
        for _ in 0..=self.heap.counts().objects {
            match at {
                None => {
                    self.heap.set_proto(o, proto)?;
                    return Ok(true);
                }
                Some(p) if p == o => return Ok(false),
                Some(p) if self.is_proxy(p)? => at = None,
                Some(p) => at = self.heap.proto(p)?,
            }
        }
        Err(fault())
    }

    /// `Object.assign` (§20.1.2.1).
    fn object_assign(&mut self, host: &mut dyn Host, a: &Args) -> X<Value> {
        let target = self.arg(a, 0)?;
        let to = self.object_of(target)?;
        self.rooted(|e| {
            e.tpush(to.into())?;
            for i in 1..a.argc {
                e.charge(host, 1)?;
                let source = e.arg(a, i)?;
                e.copy_properties(host, to, source, true, None)?;
            }
            Ok(to.into())
        })
    }

    // Object.assign uses Set. Object spread creates own data properties.
    pub(crate) fn copy_properties(
        &mut self,
        host: &mut dyn Host,
        to: ObjRef,
        source: Value,
        assign: bool,
        excluded: Option<ObjRef>,
    ) -> X<()> {
        if source.is_undefined() || source.is_null() {
            return Ok(());
        }
        self.rooted(|e| {
            let from = e.object_of(source)?;
            e.tpush(from.into())?;
            let keys = e.own_keys_list(host, from, Keys::All)?;
            e.tpush(keys.into())?;
            for j in 0..e.elements_len(keys)? {
                e.charge(host, 1)?;
                let key = Engine::key_from_list(e.element(keys, j)?)?;
                if let Some(set) = excluded {
                    if !matches!(e.own(set, key)?, Own::None) {
                        continue;
                    }
                }
                let enumerable = match e.get_own_property(host, from, key)? {
                    Own::None => false,
                    Own::Data(_, attrs) | Own::Accessor(_, _, attrs) => {
                        attrs.has(Attrs::ENUMERABLE)
                    }
                };
                if enumerable {
                    let v = e.get(host, from.into(), key)?;
                    let at = e.tpush(v)?;
                    if assign {
                        e.set(host, to.into(), key, v, true)?;
                    } else if !e.define_data(host, to.into(), key, v)? {
                        return Err(e.redefine_error(key));
                    }
                    e.trunc(at);
                }
            }
            Ok(())
        })
    }

    /// ObjectDefineProperties (§20.1.2.3.1): every descriptor read before
    /// any is defined.
    fn define_properties(&mut self, host: &mut dyn Host, o: ObjRef, props: Value) -> X<()> {
        let props = self.object_of(props)?;
        self.rooted(|e| {
            e.tpush(props.into())?;
            let keys = e.own_keys_list(host, props, Keys::All)?;
            e.tpush(keys.into())?;
            let mut descs: BudgetVec<(Key, Desc)> =
                e.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
            for i in 0..e.elements_len(keys)? {
                e.charge(host, 1)?;
                let key = Engine::key_from_list(e.element(keys, i)?)?;
                let enumerable = match e.get_own_property(host, props, key)? {
                    Own::None => false,
                    Own::Data(_, attrs) | Own::Accessor(_, _, attrs) => {
                        attrs.has(Attrs::ENUMERABLE)
                    }
                };
                if !enumerable {
                    continue;
                }
                let v = e.get(host, props.into(), key)?;
                e.tpush(v)?;
                let d = e.desc_of(host, v)?;
                e.heap.retry(|_| Ok(descs.try_reserve(1)?))?;
                descs.push_within_capacity((key, d)).map_err(|_| fault())?;
            }
            for &(key, d) in descs.iter() {
                e.charge(host, 1)?;
                if !e.define_property(host, o, key, d)? {
                    return Err(e.redefine_error(key));
                }
            }
            Ok(())
        })
    }

    /// EnumerableOwnProperties (§7.3.23) as a new array.
    pub(super) fn enumerable_own(&mut self, host: &mut dyn Host, v: Value, kind: Kind) -> X<Value> {
        let o = self.object_of(v)?;
        self.rooted(|e| {
            e.tpush(o.into())?;
            let keys = e.own_keys_list(host, o, Keys::Strings)?;
            e.tpush(keys.into())?;
            let out = e.new_array()?;
            e.tpush(out.into())?;
            for i in 0..e.elements_len(keys)? {
                e.charge(host, 1)?;
                let k = e.element(keys, i)?;
                let key = Engine::key_from_list(k)?;
                let enumerable = match e.get_own_property(host, o, key)? {
                    Own::None => false,
                    Own::Data(_, attrs) | Own::Accessor(_, _, attrs) => {
                        attrs.has(Attrs::ENUMERABLE)
                    }
                };
                if !enumerable {
                    continue;
                }
                let mark = e.heap.registers_len();
                let item = match kind {
                    Kind::Keys => e.key_for_script(k)?,
                    Kind::Values => e.get(host, o.into(), key)?,
                    Kind::Entries => {
                        let name = e.key_for_script(k)?;
                        e.tpush(name)?;
                        let value = e.get(host, o.into(), key)?;
                        e.tpush(value)?;
                        e.array_of(&[name, value])?.into()
                    }
                };
                e.tpush(item)?;
                e.array_append(out, item)?;
                e.trunc(mark);
            }
            Ok(out.into())
        })
    }

    /// SetIntegrityLevel (§7.3.15).
    fn set_integrity(&mut self, host: &mut dyn Host, o: ObjRef, level: Level) -> X<bool> {
        if !self.prevent_extensions(host, o)? {
            return Ok(false);
        }
        self.rooted(|e| {
            e.tpush(o.into())?;
            let keys = e.own_keys_list(host, o, Keys::All)?;
            e.tpush(keys.into())?;
            for i in 0..e.elements_len(keys)? {
                e.charge(host, 1)?;
                let key = Engine::key_from_list(e.element(keys, i)?)?;
                let mut d = Desc {
                    configurable: Some(false),
                    ..Desc::default()
                };
                if level == Level::Frozen {
                    match e.get_own_property(host, o, key)? {
                        Own::None => continue,
                        Own::Data(..) => d.writable = Some(false),
                        Own::Accessor(..) => {}
                    }
                }
                if !e.define_property(host, o, key, d)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// TestIntegrityLevel (§7.3.16).
    fn test_integrity(&mut self, host: &mut dyn Host, o: ObjRef, level: Level) -> X<bool> {
        if self.extensible(host, o)? {
            return Ok(false);
        }
        self.rooted(|e| {
            let keys = e.own_keys_list(host, o, Keys::All)?;
            e.tpush(keys.into())?;
            for i in 0..e.elements_len(keys)? {
                e.charge(host, 1)?;
                let key = Engine::key_from_list(e.element(keys, i)?)?;
                match e.get_own_property(host, o, key)? {
                    Own::None => {}
                    Own::Data(_, attrs) => {
                        if attrs.has(Attrs::CONFIGURABLE)
                            || (level == Level::Frozen && attrs.has(Attrs::WRITABLE))
                        {
                            return Ok(false);
                        }
                    }
                    Own::Accessor(_, _, attrs) => {
                        if attrs.has(Attrs::CONFIGURABLE) {
                            return Ok(false);
                        }
                    }
                }
            }
            Ok(true)
        })
    }

    /// `Object.prototype.toString` (§20.1.3.6).
    pub(crate) fn object_to_string(&mut self, host: &mut dyn Host, this: Value) -> X<Value> {
        if this.is_undefined() {
            return Ok(self.heap.alloc_str("[object Undefined]")?.into());
        }
        if this.is_null() {
            return Ok(self.heap.alloc_str("[object Null]")?.into());
        }
        let o = self.object_of(this)?;
        self.rooted(|e| {
            e.tpush(o.into())?;
            let builtin = if e.is_array(host, o.into())? {
                "Array"
            } else if e.callable(o.into())? {
                "Function"
            } else {
                match e.heap.class(o)? {
                    Class::Arguments { .. } => "Arguments",
                    Class::Date(_) => "Date",
                    Class::RegExp(_) => "RegExp",
                    Class::Error => "Error",
                    Class::Primitive(v) if v.as_bool().is_some() => "Boolean",
                    Class::Primitive(v) if v.is_number() => "Number",
                    Class::Primitive(v) if v.string().is_some() => "String",
                    _ => "Object",
                }
            };
            let key = e.sym_key(I::SymToStringTag)?;
            let tag = e.get(host, o.into(), key)?;
            let tag = match tag.string() {
                Some(s) => s,
                None => e.heap.alloc_str(builtin)?,
            };
            e.tpush(tag.into())?;
            let head = e.heap.alloc_str("[object ")?;
            e.tpush(head.into())?;
            let tail = e.heap.alloc_str("]")?;
            e.tpush(tail.into())?;
            let s = e.concat(head, tag)?;
            e.tpush(s.into())?;
            Ok(e.concat(s, tail)?.into())
        })
    }
}
