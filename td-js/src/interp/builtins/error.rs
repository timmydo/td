//! Error and the NativeErrors (§20.5), and `Array.prototype.toString`
//! as far as this stage reaches it.

use super::super::natives::{Args, Native};
use super::super::props::Key;
use super::super::{fault, Engine, Host, I, X};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey};
use crate::value::Value;

impl Engine {
    pub(crate) fn error_builtin(&mut self, host: &mut dyn Host, n: Native, a: &Args) -> X<Value> {
        let default = match n {
            Native::ErrorCtor => I::ErrorProto,
            Native::EvalErrorCtor => I::EvalErrorProto,
            Native::RangeErrorCtor => I::RangeErrorProto,
            Native::ReferenceErrorCtor => I::ReferenceErrorProto,
            Native::SyntaxErrorCtor => I::SyntaxErrorProto,
            Native::TypeErrorCtor => I::TypeErrorProto,
            Native::UriErrorCtor => I::UriErrorProto,
            Native::ErrorToString => return self.error_to_string(host, a.this),
            _ => return Err(fault()),
        };
        // §20.5.1.1: called as a function, it constructs all the same.
        let new_target = if a.new_target.is_undefined() {
            a.callee
        } else {
            a.new_target
        };
        let o = self.construct_from(host, new_target, default, Class::Error)?;
        let message = self.arg(a, 0)?;
        let options = self.arg(a, 1)?;
        self.rooted(|e| {
            e.tpush(o.into())?;
            let hidden = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            if !message.is_undefined() {
                let s = e.string_of(host, message)?;
                e.tpush(s.into())?;
                let key = PropertyKey::String(e.intr_atom(I::Message)?);
                e.heap.define_own(o, key, s.into(), hidden)?;
            }
            // InstallErrorCause (§20.5.8.1).
            if let Some(opts) = options.object() {
                let key = e.intr_key(I::Cause)?;
                if e.has(host, opts, key)? {
                    let cause = e.get(host, options, key)?;
                    let k = PropertyKey::String(e.intr_atom(I::Cause)?);
                    e.heap.define_own(o, k, cause, hidden)?;
                }
            }
            Ok(o.into())
        })
    }

    /// `Error.prototype.toString` (§20.5.3.4).
    fn error_to_string(&mut self, host: &mut dyn Host, this: Value) -> X<Value> {
        if this.object().is_none() {
            return Err(self.type_error("Error.prototype.toString called on a non-object"));
        }
        self.rooted(|e| {
            let mut part = |e: &mut Self, key: I, default: I| -> X<crate::value::StrRef> {
                let k = e.intr_key(key)?;
                let v = e.get(host, this, k)?;
                let s = if v.is_undefined() {
                    e.intr_atom(default)?
                } else {
                    e.tpush(v)?;
                    e.string_of(host, v)?
                };
                e.tpush(s.into())?;
                Ok(s)
            };
            let name = part(e, I::Name, I::Error)?;
            let message = part(e, I::Message, I::Empty)?;
            if e.heap.string_len(name)? == 0 {
                return Ok(message.into());
            }
            if e.heap.string_len(message)? == 0 {
                return Ok(name.into());
            }
            let sep = e.heap.intern_str(": ")?;
            e.tpush(sep.into())?;
            let head = e.concat(name, sep)?;
            e.tpush(head.into())?;
            Ok(e.concat(head, message)?.into())
        })
    }

    /// `Array.prototype.toString` (§23.1.3.36): an array's elements joined
    /// by commas, holes, `undefined` and `null` as empty strings; anything
    /// else as `Object.prototype.toString` gives it.
    pub(crate) fn array_to_string(&mut self, host: &mut dyn Host, a: &Args) -> X<Value> {
        let o = self.object_of(a.this)?;
        let this: Value = o.into();
        // `this` (a wrapper made here, perhaps) and `join` (a getter's
        // fresh function, perhaps) stay rooted to the end.
        self.rooted(|e| {
            e.tpush(this)?;
            let key = e.intr_key(I::Join)?;
            let join = e.get(host, this, key)?;
            e.tpush(join)?;
            if e.callable(join)? {
                return e.call(host, join, this, &[]);
            }
            // Until `Array.prototype.join` lands an array joins here, by
            // commas, as join would.
            if !join.is_undefined() || !e.is_array(this)? {
                return e.object_to_string(host, this);
            }
            let length = e.length_of(host, this)?;
            let length = u32::try_from(length as u64).unwrap_or(u32::MAX);
            let mut out = e.intr_atom(I::Empty)?;
            let at = e.tpush(out.into())?;
            let comma = e.heap.intern_str(",")?;
            e.tpush(comma.into())?;
            for i in 0..length {
                e.charge(host, 1)?;
                if i > 0 {
                    out = e.concat(out, comma)?;
                    e.set_abs(at, out.into())?;
                }
                let v = e.get(host, this, Key::Index(i))?;
                if v.is_undefined() || v.is_null() {
                    continue;
                }
                let piece = e.tpush(v)?;
                let s = e.string_of(host, v)?;
                e.set_abs(piece, s.into())?;
                out = e.concat(out, s)?;
                e.set_abs(at, out.into())?;
                e.trunc(piece);
            }
            Ok(out.into())
        })
    }
}
