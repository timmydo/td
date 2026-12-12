//! The few built-in functions the interpreter itself needs: the defaults
//! ToPrimitive and string concatenation reach (`Object.prototype`'s
//! `toString` and `valueOf`, `Array.prototype.toString`,
//! `Error.prototype.toString`), `Function.prototype` itself, and the test
//! runner's `print`. The built-in library proper is the next stage's.

use super::{fault, Engine, Host, I, X};
use crate::heap::object::Class;
use crate::value::{StrRef, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Native {
    Noop,
    Print,
    ObjectToString,
    ObjectValueOf,
    ArrayToString,
    ErrorToString,
}

const ALL: &[Native] = &[
    Native::Noop,
    Native::Print,
    Native::ObjectToString,
    Native::ObjectValueOf,
    Native::ArrayToString,
    Native::ErrorToString,
];

impl Engine {
    /// Runs built-in `id` with `this` and the `argc` arguments in
    /// registers from `args`.
    pub(crate) fn call_native(
        &mut self,
        host: &mut dyn Host,
        id: u32,
        this: Value,
        args: u32,
        argc: u32,
    ) -> X<Value> {
        let native = ALL.get(id as usize).copied().ok_or_else(fault)?;
        match native {
            Native::Noop => Ok(Value::UNDEFINED),
            Native::Print => self.print(host, args, argc),
            Native::ObjectToString => self.object_to_string(this),
            Native::ObjectValueOf => {
                // ToObject (§7.1.18); wrapping a primitive comes with the
                // wrapper objects.
                if this.is_undefined() || this.is_null() {
                    return Err(self.throw(
                        super::ErrorKind::Type,
                        &[super::Piece::S(
                            "Cannot convert undefined or null to object",
                        )],
                    ));
                }
                Ok(this)
            }
            Native::ArrayToString => {
                if self.is_array(this)? {
                    self.array_join(host, this)
                } else {
                    self.object_to_string(this)
                }
            }
            Native::ErrorToString => self.error_to_string(host, this),
        }
    }

    /// `print(...args)`: each argument's string, separated by spaces, as
    /// one line to the host.
    fn print(&mut self, host: &mut dyn Host, args: u32, argc: u32) -> X<Value> {
        let mark = self.heap.registers_len();
        let r = (|| -> X<()> {
            let mut line: StrRef = self.intr_atom(I::Empty)?;
            let at = self.tpush(line.into())?;
            let space = self.heap.intern_str(" ")?;
            self.tpush(space.into())?;
            for i in 0..argc {
                let v = self.abs(args + i)?;
                let s = self.string_of(host, v)?;
                let piece = self.tpush(s.into())?;
                if i > 0 {
                    line = self.concatenate(line, space)?;
                    self.set_abs(at, line.into())?;
                }
                line = self.concatenate(line, s)?;
                self.set_abs(at, line.into())?;
                self.trunc(piece);
            }
            self.heap.flatten(line)?;
            host.print(self.heap.string(line)?);
            Ok(())
        })();
        self.trunc(mark);
        r?;
        Ok(Value::UNDEFINED)
    }

    /// Object.prototype.toString (§20.1.3.6) for the classes there are.
    fn object_to_string(&mut self, this: Value) -> X<Value> {
        let tag = match this.object() {
            None if this.is_undefined() => "[object Undefined]",
            None if this.is_null() => "[object Null]",
            None => match this.kind() {
                crate::ValueKind::Number => "[object Number]",
                crate::ValueKind::String => "[object String]",
                crate::ValueKind::Boolean => "[object Boolean]",
                _ => "[object Symbol]",
            },
            Some(o) => match self.heap.class(o)? {
                Class::Array { .. } => "[object Array]",
                Class::Closure { code: Some(_), .. } | Class::Native(_) => "[object Function]",
                _ => "[object Object]",
            },
        };
        Ok(self.heap.alloc_str(tag)?.into())
    }

    /// Array.prototype.toString as `join(",")` (§23.1.3.18): holes,
    /// `undefined` and `null` as empty strings.
    fn array_join(&mut self, host: &mut dyn Host, this: Value) -> X<Value> {
        let arr = this.object().ok_or_else(fault)?;
        let length = match self.heap.class(arr)? {
            Class::Array { length, .. } => *length,
            _ => return Err(fault()),
        };
        let mark = self.heap.registers_len();
        let r = (|| -> X<Value> {
            let mut out = self.intr_atom(I::Empty)?;
            let at = self.tpush(out.into())?;
            let comma = self.heap.intern_str(",")?;
            self.tpush(comma.into())?;
            for i in 0..length {
                if i % 4096 == 4095 {
                    self.check_host(host)?;
                }
                if i > 0 {
                    out = self.concatenate(out, comma)?;
                    self.set_abs(at, out.into())?;
                }
                let v = self.get(host, this, super::props::Key::Index(i))?;
                if v.is_undefined() || v.is_null() {
                    continue;
                }
                let piece = self.tpush(v)?;
                let s = self.string_of(host, v)?;
                self.set_abs(piece, s.into())?;
                out = self.concatenate(out, s)?;
                self.set_abs(at, out.into())?;
                self.trunc(piece);
            }
            Ok(out.into())
        })();
        self.trunc(mark);
        r
    }

    /// Error.prototype.toString (§20.5.3.4).
    fn error_to_string(&mut self, host: &mut dyn Host, this: Value) -> X<Value> {
        if this.object().is_none() {
            return Err(self.throw(
                super::ErrorKind::Type,
                &[super::Piece::S(
                    "Error.prototype.toString called on a non-object",
                )],
            ));
        }
        let mark = self.heap.registers_len();
        let r = (|| -> X<Value> {
            let key = self.intr_key(I::Name)?;
            let name = self.get(host, this, key)?;
            let name = if name.is_undefined() {
                self.intr_atom(I::Error)?
            } else {
                let at = self.tpush(name)?;
                let s = self.string_of(host, name)?;
                self.set_abs(at, s.into())?;
                s
            };
            self.tpush(name.into())?;
            let key = self.intr_key(I::Message)?;
            let message = self.get(host, this, key)?;
            let message = if message.is_undefined() {
                self.intr_atom(I::Empty)?
            } else {
                let at = self.tpush(message)?;
                let s = self.string_of(host, message)?;
                self.set_abs(at, s.into())?;
                s
            };
            self.tpush(message.into())?;
            if self.heap.string_len(name)? == 0 {
                return Ok(message.into());
            }
            if self.heap.string_len(message)? == 0 {
                return Ok(name.into());
            }
            let sep = self.heap.intern_str(": ")?;
            self.tpush(sep.into())?;
            let head = self.concatenate(name, sep)?;
            self.tpush(head.into())?;
            Ok(self.concatenate(head, message)?.into())
        })();
        self.trunc(mark);
        r
    }
}
