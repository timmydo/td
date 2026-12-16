//! Function (§20.2): `Function.prototype`'s `bind`, `toString` and
//! `@@hasInstance`, and InstanceofOperator (§13.10.2) with
//! OrdinaryHasInstance (§7.3.21). `call` and `apply` are unwrapped where
//! the interpreter enters a callee, so a call through them adds no Rust
//! frame. The Function constructor shares dynamic compilation with eval.

use super::super::natives::{Args, Native, TABLE};
use super::super::props::Key;
use super::super::{fault, Engine, Host, I, X};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey};
use crate::value::Value;
use td_alloc::BudgetVec;

impl Engine {
    pub(crate) fn function_builtin(
        &mut self,
        host: &mut dyn Host,
        n: Native,
        a: &Args,
    ) -> X<Value> {
        match n {
            Native::FunctionCtor => {
                self.dynamic_function(host, a, "(function anonymous(", I::FunctionProto)
            }
            Native::AsyncFunctionCtor => {
                self.dynamic_function(host, a, "(async function anonymous(", I::AsyncFunctionProto)
            }
            Native::AsyncGeneratorFunctionCtor => self.dynamic_function(
                host,
                a,
                "(async function* anonymous(",
                I::AsyncGeneratorFunctionProto,
            ),
            Native::GeneratorFunctionCtor => {
                self.dynamic_function(host, a, "(function* anonymous(", I::GeneratorFunctionProto)
            }
            Native::FunctionBind => self.bind(host, a),
            Native::FunctionToString => self.function_to_string(host, a.this),
            Native::FunctionHasInstance => {
                let v = self.arg(a, 0)?;
                Ok(Value::bool(self.ordinary_has_instance(host, a.this, v)?))
            }
            // `enter` unwraps these before a built-in would run.
            _ => Err(fault()),
        }
    }

    /// `Function.prototype.bind` (§20.2.3.2) and BoundFunctionCreate
    /// (§10.4.1.3).
    fn bind(&mut self, host: &mut dyn Host, a: &Args) -> X<Value> {
        let target = a.this;
        let callable = self.callable(target)?;
        let Some(target_obj) = target.object().filter(|_| callable) else {
            return Err(self.type_error("Bind must be called on a function"));
        };
        let this = self.arg(a, 0)?;
        let count = a.argc.saturating_sub(1);
        let mut args: BudgetVec<Value> = self
            .heap
            .retry(|h| Ok(BudgetVec::with_capacity(&h.budget, count as usize)?))?;
        for i in 0..count {
            self.charge(host, 1)?;
            let v = self.arg(a, i + 1)?;
            args.push_within_capacity(v).map_err(|_| fault())?;
        }
        let proto = self.heap.proto(target_obj)?;
        let f = self
            .heap
            .alloc_class(proto, Class::Bound { target, this, args })?;
        self.rooted(|e| {
            e.tpush(f.into())?;
            // The bound function's length (§20.2.3.2 steps 4 to 6).
            let length_key = e.intr_key(I::Length)?;
            let mut length = 0.0;
            if !matches!(
                e.own(target_obj, length_key)?,
                super::super::props::Own::None
            ) {
                let l = e.get(host, target, length_key)?;
                if let Some(x) = l.as_number() {
                    length = if x == f64::INFINITY {
                        x
                    } else if x == f64::NEG_INFINITY {
                        0.0
                    } else {
                        let whole = e.integer_of(host, l)?;
                        (whole - f64::from(count)).max(0.0)
                    };
                }
            }
            let fixed = Attrs::new(Attrs::CONFIGURABLE);
            let key = PropertyKey::String(e.intr_atom(I::Length)?);
            e.heap.define_own(f, key, Value::number(length), fixed)?;
            let name_key = e.intr_key(I::Name)?;
            let name = e.get(host, target, name_key)?;
            let name = match name.string() {
                Some(s) => s,
                None => e.intr_atom(I::Empty)?,
            };
            e.tpush(name.into())?;
            let prefix = e.heap.intern_str("bound ")?;
            e.tpush(prefix.into())?;
            let full = e.concat(prefix, name)?;
            let key = PropertyKey::String(e.intr_atom(I::Name)?);
            e.heap.define_own(f, key, full.into(), fixed)?;
            Ok(f.into())
        })
    }

    /// Function.prototype.toString (§20.2.3.5).
    fn function_to_string(&mut self, host: &mut dyn Host, this: Value) -> X<Value> {
        let Some(o) = this.object() else {
            return Err(
                self.type_error("Function.prototype.toString requires that 'this' be a Function")
            );
        };
        let name = match self.heap.class(o)? {
            Class::Native(id) => TABLE
                .get(*id as usize)
                .map(|&(_, name, ..)| name)
                .unwrap_or(""),
            Class::Closure { code: Some(c), .. } => {
                let Class::Code(code) = self.heap.class(*c)? else {
                    return Err(fault());
                };
                if let Some(bytes) = &code.source {
                    let source = bytes.try_clone().map_err(super::super::oom)?;
                    let range = code.span.start as usize..code.span.end as usize;
                    for _ in range.clone() {
                        self.charge(host, 1)?
                    }
                    return self.source_string(source.get(range).ok_or_else(fault)?);
                }
                ""
            }
            Class::Bound { .. } | Class::Promise(crate::heap::promise::Record::Function(..)) => "",
            _ => {
                return Err(self
                    .type_error("Function.prototype.toString requires that 'this' be a Function"))
            }
        };
        let mut text = [0u8; 96];
        let mut len = 0;
        let mut put = |s: &[u8]| {
            for &b in s {
                if let Some(slot) = text.get_mut(len) {
                    *slot = b;
                    len += 1;
                }
            }
        };
        put(b"function ");
        put(name.as_bytes());
        put(b"() { [native code] }");
        let bytes = text.get(..len).ok_or_else(fault)?;
        Ok(self
            .heap
            .alloc_string(crate::StrView::Latin1(bytes))?
            .into())
    }

    /// InstanceofOperator (§13.10.2): `@@hasInstance` first, then
    /// OrdinaryHasInstance, a bound function's target in its place. The
    /// intrinsic `Function.prototype[@@hasInstance]` is run inline, so a
    /// chain of bound functions is followed by a loop, not by calls.
    pub(crate) fn instance_of(&mut self, host: &mut dyn Host, v: Value, target: Value) -> X<bool> {
        let mut target = target;
        for _ in 0..=self.heap.counts().objects {
            // Each step a lookup, and the next a bound function unwrapped
            // ("Bounded work").
            self.charge(host, 1)?;
            if target.object().is_none() {
                return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
            }
            let key = self.sym_key(I::SymHasInstance)?;
            let handler = self.get_method(host, target, key)?;
            match handler {
                Some(h) if !self.is_native(h, Native::FunctionHasInstance)? => {
                    let r = self.call(host, h, target, &[v])?;
                    return self.truthy(r);
                }
                Some(_) => {}
                None => {
                    if !self.callable(target)? {
                        return Err(
                            self.type_error("Right-hand side of 'instanceof' is not callable")
                        );
                    }
                }
            }
            if let Some(Class::Bound { target: t, .. }) =
                target.object().map(|o| self.heap.class(o)).transpose()?
            {
                target = *t;
                continue;
            }
            return self.ordinary_has_instance(host, target, v);
        }
        Err(fault())
    }

    /// OrdinaryHasInstance (§7.3.21).
    pub(super) fn ordinary_has_instance(
        &mut self,
        host: &mut dyn Host,
        c: Value,
        v: Value,
    ) -> X<bool> {
        if !self.callable(c)? {
            return Ok(false);
        }
        if let Some(Class::Bound { target, .. }) =
            c.object().map(|o| self.heap.class(o)).transpose()?
        {
            let target = *target;
            return self.instance_of(host, v, target);
        }
        let Some(mut o) = v.object() else {
            return Ok(false);
        };
        let key: Key = self.intr_key(I::Prototype)?;
        let proto = self.get(host, c, key)?;
        let Some(p) = proto.object() else {
            return Err(self.type_error("Function has non-object prototype in instanceof check"));
        };
        for _ in 0..=self.heap.counts().objects {
            match self.heap.proto(o)? {
                Some(next) if next == p => return Ok(true),
                Some(next) => o = next,
                None => return Ok(false),
            }
        }
        Err(fault())
    }

    /// Whether `v` is a function object of built-in `native`.
    pub(crate) fn is_native(&self, v: Value, native: Native) -> X<bool> {
        Ok(match v.object() {
            Some(o) => matches!(self.heap.class(o)?, Class::Native(id) if *id == native as u32),
            None => false,
        })
    }
}
