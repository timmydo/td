//! ClassDefinitionEvaluation and InitializeInstanceElements (§15.7,
//! §7.3). The key and initializer are captured once per class evaluation.
use super::props::{Desc, Own};
use super::*;

impl Engine {
    pub(super) fn class_op(
        &mut self,
        h: &mut dyn Host,
        base: u32,
        code: &Code,
        op: Op,
        a: impl Fn(usize) -> X<u32>,
    ) -> X<()> {
        let reg = |e: &Self, i| e.reg(base, a(i)?);
        let obj = |e: &Self, i| reg(e, i)?.object().ok_or_else(fault);
        match op {
            Op::Class => {
                let proto = self.make_class(h, obj(self, 0)?, reg(self, 1)?)?;
                self.set_reg(base, a(2)?, proto.into())
            }
            Op::ComputedName | Op::FieldName => {
                let f = obj(self, 0)?;
                let kind = self.closure_kind(f)?;
                let (key, private) = if op == Op::FieldName {
                    let (_, field, _, _) = self.method_context(h)?;
                    let Class::Closure { key, private, .. } = self.heap.class(field)? else {
                        return Err(fault());
                    };
                    (*key, *private)
                } else {
                    (reg(self, 1)?, false)
                };
                self.name_method(h, f, key, private, kind)
            }
            Op::PrivateName => {
                let key = code
                    .consts
                    .get(a(1)? as usize)
                    .and_then(|v| v.string())
                    .ok_or_else(fault)?;
                let symbol = self.heap.alloc_symbol(Some(key))?;
                self.set_reg(base, a(0)?, symbol.into())
            }
            Op::SetHome | Op::SetFields => {
                let (f, o) = (obj(self, 0)?, obj(self, 1)?);
                let Class::Closure { home, fields, .. } = self.heap.class_mut(f)? else {
                    return Err(fault());
                };
                if op == Op::SetHome {
                    *home = Some(o);
                } else {
                    *fields = Some(o);
                }
                Ok(())
            }
            Op::PublicElement | Op::PrivateElement => {
                let list = obj(self, 0)?;
                let key = reg(self, 1)?;
                let f = obj(self, 2)?;
                let private = op == Op::PrivateElement;
                let Class::Closure {
                    home: Some(o),
                    key: k,
                    private: p,
                    ..
                } = self.heap.class_mut(f)?
                else {
                    return Err(fault());
                };
                *k = key;
                *p = private;
                let o = *o;
                let kind = self.closure_kind(f)?;
                let method = !matches!(kind, CodeKind::Field | CodeKind::StaticBlock);
                if method {
                    self.name_method(h, f, key, private, kind)?;
                }
                if method && !private {
                    let k = self.key_of(h, key, true)?;
                    let mut d = Desc {
                        enumerable: Some(false),
                        configurable: Some(true),
                        ..Desc::default()
                    };
                    match kind {
                        CodeKind::Getter => d.get = Some(f.into()),
                        CodeKind::Setter => d.set = Some(f.into()),
                        _ => {
                            d.value = Some(f.into());
                            d.writable = Some(true);
                        }
                    }
                    if !self.define_property(h, o, k, d)? {
                        return Err(self.type_error("Cannot define class method"));
                    }
                } else {
                    self.array_append(list, f.into())?;
                }
                Ok(())
            }
            Op::Fields => {
                let (_, ctor, _, _) = self.method_context(h)?;
                let Class::Closure {
                    fields: Some(list), ..
                } = self.heap.class(ctor)?
                else {
                    return Err(fault());
                };
                self.set_reg(base, a(0)?, (*list).into())
            }
            Op::PrivateMethods => {
                let list = obj(self, 0)?;
                let this = obj(self, 1)?;
                let mut i = 0;
                while let Some(f) = self.element_at(list, i)? {
                    self.charge(h, 1)?;
                    let kind = self.closure_kind(f)?;
                    if !matches!(kind, CodeKind::Field | CodeKind::StaticBlock) {
                        let Class::Closure {
                            key, private: true, ..
                        } = self.heap.class(f)?
                        else {
                            return Err(fault());
                        };
                        self.private_add(this, *key, f.into(), kind)?;
                    }
                    i = i.checked_add(1).ok_or_else(fault)?;
                }
                Ok(())
            }
            Op::NextField => {
                let list = obj(self, 1)?;
                let mut i = reg(self, 2)?.as_int().ok_or_else(fault)?;
                let mut next = Value::UNDEFINED;
                while let Some(f) = self.element_at(list, i)? {
                    self.charge(h, 1)?;
                    i = i.checked_add(1).ok_or_else(fault)?;
                    if matches!(
                        self.closure_kind(f)?,
                        CodeKind::Field | CodeKind::StaticBlock
                    ) {
                        next = f.into();
                        break;
                    }
                }
                self.set_reg(base, a(2)?, Value::int(i))?;
                self.set_reg(base, a(0)?, next)
            }
            Op::FieldValue => {
                let (o, f, v) = (obj(self, 0)?, obj(self, 1)?, reg(self, 2)?);
                let Class::Closure { key, private, .. } = self.heap.class(f)? else {
                    return Err(fault());
                };
                if key.is_undefined() {
                    return Ok(());
                }
                if *private {
                    self.private_add(o, *key, v, CodeKind::Field)
                } else {
                    let k = self.key_of(h, *key, true)?;
                    if !self.define_data(h, o.into(), k, v)? {
                        return Err(self.type_error("Cannot define class field"));
                    }
                    Ok(())
                }
            }
            Op::HasPrivate => {
                let Some(r) = reg(self, 2)?.object() else {
                    return Err(self.type_error("Private brand check requires object"));
                };
                let key = Self::private_key(reg(self, 1)?)?;
                let found = match self.heap.obj(r)?.private {
                    None => false,
                    Some(slots) => self.heap.get_own(slots, key)?.is_some(),
                };
                self.set_reg(base, a(0)?, Value::bool(found))
            }
            Op::GetPrivate | Op::SetPrivate => {
                let read = op == Op::GetPrivate;
                let this = reg(self, usize::from(read))?;
                let k = Key::Prop(Self::private_key(reg(self, 1 + usize::from(read))?)?);
                let Some(o) = this.object() else {
                    return Err(self.type_error("Private member requires object"));
                };
                let Some(slots) = self.heap.obj(o)?.private else {
                    return Err(self.type_error("Private member not found"));
                };
                match (read, self.own(slots, k)?) {
                    (_, Own::None) => Err(self.type_error("Private member not found")),
                    (true, Own::Data(v, _)) => self.set_reg(base, a(0)?, v),
                    (true, Own::Accessor(get, ..)) => {
                        if get.is_undefined() {
                            return Err(self.type_error("No private getter"));
                        }
                        let v = self.call(h, get, this, &[])?;
                        self.set_reg(base, a(0)?, v)
                    }
                    (false, Own::Accessor(_, set, _)) => {
                        if set.is_undefined() {
                            return Err(self.type_error("No private setter"));
                        }
                        self.call(h, set, this, &[reg(self, 2)?])?;
                        Ok(())
                    }
                    (false, Own::Data(..)) => self.set(h, slots.into(), k, reg(self, 2)?, true),
                }
            }
            Op::CheckThis => {
                if reg(self, 0)? == Value::HOLE {
                    // A direct eval can share a receiver initialized
                    // after entering the script.
                    let this = self.super_this(h)?;
                    self.set_reg(base, a(0)?, this)?;
                }
                Ok(())
            }
            Op::SuperThis => {
                let v = self.super_this(h)?;
                self.set_reg(base, a(0)?, v)
            }
            Op::SuperCtor | Op::SuperBase => {
                let (_, f, _, _) = self.method_context(h)?;
                let Class::Closure { home: Some(o), .. } = self.heap.class(f)? else {
                    return Err(fault());
                };
                let p = self.heap.proto(if op == Op::SuperCtor { f } else { *o })?;
                self.set_reg(base, a(0)?, p.map_or(Value::NULL, Value::from))
            }
            Op::BindThis => {
                let (env, _, slot, _) = self.method_context(h)?;
                if self.heap.env_get(env, slot)? != Value::HOLE {
                    return Err(self.throw(ErrorKind::Reference, &[Piece::S("super called twice")]));
                }
                self.heap.env_set(env, slot, reg(self, 0)?)?;
                Ok(())
            }
            Op::GetSuper => {
                let receiver = self.super_this(h)?;
                let parent = reg(self, 1)?;
                if parent.is_null() {
                    return Err(self.read_error(parent, reg(self, 2)?));
                }
                let k = self.key_of(h, reg(self, 2)?, false)?;
                let value = self.get_from(h, parent, k, receiver)?;
                self.set_reg(base, a(0)?, value)
            }
            Op::SetSuper => {
                let receiver = self.super_this(h)?;
                let parent = reg(self, 0)?;
                if parent.is_null() {
                    return Err(self.write_error(parent, reg(self, 1)?));
                }
                let k = self.key_of(h, reg(self, 1)?, true)?;
                self.rooted(|e| {
                    if let Key::Prop(p) = k {
                        e.tpush(p.value())?;
                    }
                    if !e.set_from(h, parent, k, reg(e, 2)?, receiver)? && e.strict()? {
                        return Err(e.type_error("Cannot set property of super"));
                    }
                    Ok(())
                })
            }
            Op::DeleteSuper => Err(self.throw(
                ErrorKind::Reference,
                &[Piece::S("Cannot delete super property")],
            )),
            _ => Err(fault()),
        }
    }

    fn make_class(&mut self, h: &mut dyn Host, ctor: ObjRef, parent: Value) -> X<ObjRef> {
        let proto = if parent == Value::HOLE {
            Some(self.intr_obj(I::ObjectProto)?)
        } else if parent.is_null() {
            None
        } else {
            if !self.constructor(h, parent)? {
                return Err(self.type_error("A class must extend a constructor or null"));
            }
            let proto = self.get(h, parent, self.intr_key(I::Prototype)?)?;
            if !proto.is_null() && proto.object().is_none() {
                return Err(self.type_error("Invalid superclass prototype"));
            }
            self.heap.set_proto(ctor, parent.object())?;
            proto.object()
        };
        let p = self.heap.alloc_object(proto)?;
        let Class::Closure { home, .. } = self.heap.class_mut(ctor)? else {
            return Err(fault());
        };
        *home = Some(p);
        self.heap.define_own(
            ctor,
            PropertyKey::String(self.intr_atom(I::Prototype)?),
            p.into(),
            Attrs::new(0),
        )?;
        self.heap.define_own(
            p,
            PropertyKey::String(self.intr_atom(I::Constructor)?),
            ctor.into(),
            Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE),
        )?;
        Ok(p)
    }

    pub(super) fn closure_kind(&self, f: ObjRef) -> X<CodeKind> {
        let Class::Closure {
            code: Some(code), ..
        } = self.heap.class(f)?
        else {
            return Err(fault());
        };
        let Class::Code(unit) = self.heap.class(*code)? else {
            return Err(fault());
        };
        Ok(unit.kind)
    }

    fn name_method(
        &mut self,
        h: &mut dyn Host,
        f: ObjRef,
        key: Value,
        private: bool,
        kind: CodeKind,
    ) -> X<()> {
        self.rooted(|e| {
            let mut name = if let Some(s) = key.symbol() {
                match e.heap.symbol_description(s)? {
                    None => e.intr_atom(I::Empty)?,
                    Some(d) if private => d,
                    Some(d) => {
                        let open = e.heap.intern_str("[")?;
                        e.tpush(open.into())?;
                        let a = e.concat(open, d)?;
                        e.tpush(a.into())?;
                        let close = e.heap.intern_str("]")?;
                        e.tpush(close.into())?;
                        e.concat(a, close)?
                    }
                }
            } else {
                e.string_of(h, key)?
            };
            if matches!(kind, CodeKind::Getter | CodeKind::Setter) {
                e.tpush(name.into())?;
                let prefix = e.heap.intern_str(if kind == CodeKind::Getter {
                    "get "
                } else {
                    "set "
                })?;
                e.tpush(prefix.into())?;
                name = e.concat(prefix, name)?;
            }
            e.heap.define_own(
                f,
                PropertyKey::String(e.intr_atom(I::Name)?),
                name.into(),
                Attrs::new(Attrs::CONFIGURABLE),
            )?;
            Ok(())
        })
    }

    fn element_at(&self, list: ObjRef, index: i32) -> X<Option<ObjRef>> {
        let Class::Array { elements, .. } = self.heap.class(list)? else {
            return Err(fault());
        };
        elements
            .get(index as usize)
            .map(|v| v.object().ok_or_else(fault))
            .transpose()
    }

    fn private_key(v: Value) -> X<PropertyKey> {
        Ok(PropertyKey::Symbol(v.symbol().ok_or_else(fault)?))
    }
    fn private_add(&mut self, o: ObjRef, key: Value, v: Value, kind: CodeKind) -> X<()> {
        let k = Self::private_key(key)?;
        let slots = match self.heap.obj(o)?.private {
            Some(s) => s,
            None => {
                let s = self.heap.alloc_object(None)?;
                self.heap.obj_mut(o)?.private = Some(s);
                s
            }
        };
        let old = self.own(slots, Key::Prop(k))?;
        let allowed = match old {
            Own::None => true,
            Own::Accessor(g, s, _) => {
                kind == CodeKind::Getter && g.is_undefined()
                    || kind == CodeKind::Setter && s.is_undefined()
            }
            _ => false,
        };
        if !allowed {
            return Err(self.type_error("Private member already defined"));
        }
        if matches!(kind, CodeKind::Getter | CodeKind::Setter) {
            return self.define_accessor(slots.into(), Key::Prop(k), v, kind == CodeKind::Getter);
        }
        let attrs = if kind == CodeKind::Field {
            Attrs::new(Attrs::WRITABLE)
        } else {
            Attrs::new(0)
        };
        self.heap.define_own(slots, k, v, attrs)?;
        Ok(())
    }

    fn method_context(&mut self, h: &mut dyn Host) -> X<(EnvRef, ObjRef, u32, u32)> {
        let mut cur = self.frame()?.env;
        while let Some(env) = cur {
            self.charge(h, 1)?;
            let record = self.heap.env(env)?;
            if let (Some(method), [Some(this), Some(target)]) = (record.method, record.context) {
                return Ok((env, method, this, target));
            }
            cur = record.parent;
        }
        Err(fault())
    }
    fn check_this(&mut self, v: Value) -> X<()> {
        if v == Value::HOLE {
            return Err(self.throw(
                ErrorKind::Reference,
                &[Piece::S("Must call super before accessing this")],
            ));
        }
        Ok(())
    }
    pub(super) fn super_this(&mut self, h: &mut dyn Host) -> X<Value> {
        let (env, _, slot, _) = self.method_context(h)?;
        let v = self.heap.env_get(env, slot)?;
        self.check_this(v)?;
        Ok(v)
    }
    pub(super) fn super_target(&mut self, h: &mut dyn Host) -> X<Value> {
        let (env, _, _, slot) = self.method_context(h)?;
        Ok(self.heap.env_get(env, slot)?)
    }
    pub(super) fn forward_args(&mut self, h: &mut dyn Host, call: u32, args: Value) -> X<u32> {
        let len = self.length_of(h, args)?;
        if len > MAX_ARGUMENTS as f64 {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Too many arguments")]));
        }
        let n = len as u32;
        let start = off(call, REG_PARAMS)?;
        self.grow_registers(start, n)?;
        for i in 0..n {
            self.charge(h, 1)?;
            let v = self.get(h, args, Key::Index(i))?;
            self.set_abs(off(start, i)?, v)?;
        }
        Ok(n)
    }
}
