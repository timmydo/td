//! Error, NativeErrors and Array.prototype.toString.

use super::super::natives::{Args, Native};
use super::super::{fault, Engine, Host, I, X};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey};
use crate::value::Value;

impl Engine {
    pub(crate) fn error_builtin(&mut self, host: &mut dyn Host, n: Native, a: &Args) -> X<Value> {
        let default = match n {
            Native::ErrorCtor => I::ErrorProto,
            Native::AggregateErrorCtor => I::AggregateErrorProto,
            Native::SuppressedErrorCtor => I::SuppressedErrorProto,
            Native::ErrorIsError => {
                let class = self
                    .arg(a, 0)?
                    .object()
                    .map(|o| self.heap.class(o))
                    .transpose()?;
                return Ok(Value::bool(matches!(class, Some(Class::Error))));
            }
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
        let offset = match n {
            Native::AggregateErrorCtor => 1,
            Native::SuppressedErrorCtor => 2,
            _ => 0,
        };
        let message = self.arg(a, offset)?;
        let options = self.arg(a, offset + 1)?;
        self.rooted(|e| {
            e.tpush(o.into())?;
            let hidden = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            if !message.is_undefined() {
                let s = e.string_of(host, message)?;
                e.tpush(s.into())?;
                let key = PropertyKey::String(e.intr_atom(I::Message)?);
                e.heap.define_own(o, key, s.into(), hidden)?;
            }
            if n == Native::SuppressedErrorCtor {
                for (i, name) in [(0, "error"), (1, "suppressed")] {
                    let key = e.heap.intern_str(name)?;
                    e.heap
                        .define_own(o, PropertyKey::String(key), e.arg(a, i)?, hidden)?;
                }
                return Ok(o.into());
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
            if n == Native::AggregateErrorCtor {
                let errors = e.arg(a, 0)?;
                let method = e.iterator_method(host, errors)?;
                e.tpush(method)?;
                let values = e.new_array()?;
                e.tpush(values.into())?;
                e.consume_iterable(host, errors, method, |e, _, value, _| {
                    e.array_append(values, value)
                })?;
                let key = PropertyKey::String(e.intr_atom(I::Errors)?);
                e.heap.define_own(o, key, values.into(), hidden)?;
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

    /// §23.1.3.36 calls join or falls back to Object.prototype.toString.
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
            e.object_to_string(host, this)
        })
    }
}
