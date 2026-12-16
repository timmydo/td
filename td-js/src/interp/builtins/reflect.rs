//! Reflect (§28.1). Apply and construct enter through spread_apply.
use super::super::natives::{Args, Native};
use super::super::props::Keys;
use super::super::{fault, Engine, Host, X};
use crate::Value;

impl Engine {
    pub(crate) fn reflect_builtin(&mut self, host: &mut dyn Host, n: Native, a: &Args) -> X<Value> {
        use Native as N;
        let target = self.arg(a, 0)?;
        let Some(o) = target.object() else {
            return Err(self.type_error("Reflect requires an object target"));
        };
        let arg = self.arg(a, 1)?;
        match n {
            N::ReflectGetPrototypeOf => Ok(self
                .get_prototype(host, o)?
                .map_or(Value::NULL, Value::from)),
            N::ReflectIsExtensible => Ok(Value::bool(self.extensible(host, o)?)),
            N::ReflectOwnKeys => self.script_keys(host, o, Keys::All),
            N::ReflectPreventExtensions => Ok(Value::bool(self.prevent_extensions(host, o)?)),
            N::ReflectSetPrototypeOf => {
                let proto = self.proto_arg(arg)?;
                Ok(Value::bool(self.set_prototype(host, o, proto)?))
            }
            _ => self.rooted(|e| {
                let create = matches!(n, N::ReflectDefineProperty | N::ReflectSet);
                let key = e.key_of(host, arg, create)?;
                e.tpush(Self::key_value(key))?;
                match n {
                    N::ReflectDefineProperty => {
                        let d = e.desc_of(host, e.arg(a, 2)?)?;
                        Ok(Value::bool(e.define_property(host, o, key, d)?))
                    }
                    N::ReflectDeleteProperty => {
                        Ok(Value::bool(e.delete(host, target, key, false)?))
                    }
                    N::ReflectGet => {
                        let receiver = if a.argc > 2 { e.arg(a, 2)? } else { target };
                        e.get_from(host, target, key, receiver)
                    }
                    N::ReflectGetOwnPropertyDescriptor => {
                        let own = e.get_own_property(host, o, key)?;
                        e.desc_object(host, own)
                    }
                    N::ReflectHas => Ok(Value::bool(e.has(host, o, key)?)),
                    N::ReflectSet => {
                        let receiver = if a.argc > 3 { e.arg(a, 3)? } else { target };
                        let value = e.arg(a, 2)?;
                        Ok(Value::bool(e.set_from(host, target, key, value, receiver)?))
                    }
                    _ => Err(fault()),
                }
            }),
        }
    }
}
