//! Boolean (§20.3) and Symbol (§20.4): the constructors, their
//! prototypes' methods, and the GlobalSymbolRegistry.

use super::super::natives::{Args, Native};
use super::super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey};
use crate::value::{SymRef, Value};

impl Engine {
    pub(crate) fn primitive_builtin(
        &mut self,
        host: &mut dyn Host,
        n: Native,
        a: &Args,
    ) -> X<Value> {
        let a0 = self.arg(a, 0)?;
        match n {
            Native::BooleanCtor => {
                let b = Value::bool(self.truthy(a0)?);
                if a.new_target.is_undefined() {
                    return Ok(b);
                }
                let o =
                    self.construct_from(host, a.new_target, I::BooleanProto, Class::Primitive(b))?;
                Ok(o.into())
            }
            Native::BooleanToString => {
                let b = self.this_boolean(a.this)?;
                Ok(self.intr(if b { I::True } else { I::False })?)
            }
            Native::BooleanValueOf => Ok(Value::bool(self.this_boolean(a.this)?)),
            Native::SymbolCtor => {
                if !a.new_target.is_undefined() {
                    return Err(self.type_error("Symbol is not a constructor"));
                }
                let description = if a0.is_undefined() {
                    None
                } else {
                    Some(self.string_of(host, a0)?)
                };
                Ok(self.heap.alloc_symbol(description)?.into())
            }
            Native::SymbolFor => self.symbol_for(host, a0),
            Native::SymbolKeyFor => {
                let Some(s) = a0.symbol() else {
                    return Err(self.throw(
                        ErrorKind::Type,
                        &[Piece::V(a0), Piece::S(" is not a symbol")],
                    ));
                };
                let keys = self.intr_obj(I::SymbolKeys)?;
                Ok(self
                    .heap
                    .get_own(keys, PropertyKey::Symbol(s))?
                    .map_or(Value::UNDEFINED, |p| p.0))
            }
            Native::SymbolToString => {
                let s = self.this_symbol(a.this)?;
                Ok(self.symbol_descriptive(s)?.into())
            }
            Native::SymbolValueOf | Native::SymbolToPrimitive => {
                Ok(self.this_symbol(a.this)?.into())
            }
            Native::NumberCtor => {
                let x = if a.argc == 0 {
                    0.0
                } else {
                    let number = self.numeric_of(host, a0)?;
                    if let Some(n) = number.as_number() {
                        n
                    } else {
                        self.big_number(number)?
                    }
                };
                if a.new_target.is_undefined() {
                    return Ok(Value::number(x));
                }
                let v = Value::number(x);
                Ok(self
                    .construct_from(host, a.new_target, I::NumberProto, Class::Primitive(v))?
                    .into())
            }
            Native::NumberValueOf => Ok(Value::number(self.this_number(a.this)?)),
            Native::NumberToString => {
                let x = self.this_number(a.this)?;
                let radix = if a0.is_undefined() {
                    10.0
                } else {
                    self.integer_of(host, a0)?
                };
                if !(2.0..=36.0).contains(&radix) {
                    return Err(self.throw(
                        ErrorKind::Range,
                        &[Piece::S("toString() radix must be between 2 and 36")],
                    ));
                }
                if radix == 10.0 || !x.is_finite() {
                    return Ok(self.number_string(x)?.into());
                }
                let mut text = [0u8; super::super::numconv::RADIX_TEXT];
                let (start, end) =
                    super::super::numconv::number_to_radix(x, radix as u32, &mut text);
                let bytes = text.get(start..end).ok_or_else(fault)?;
                Ok(self
                    .heap
                    .alloc_string(crate::StrView::Latin1(bytes))?
                    .into())
            }
            Native::StringCtor => {
                let s = if a.argc == 0 {
                    self.intr_atom(I::Empty)?
                } else if let (true, Some(sym)) = (a.new_target.is_undefined(), a0.symbol()) {
                    return Ok(self.symbol_descriptive(sym)?.into());
                } else {
                    self.string_of(host, a0)?
                };
                if a.new_target.is_undefined() {
                    return Ok(s.into());
                }
                self.rooted(|e| {
                    e.tpush(s.into())?;
                    let o = e.construct_from(
                        host,
                        a.new_target,
                        I::StringProto,
                        Class::Primitive(s.into()),
                    )?;
                    Ok(o.into())
                })
            }
            Native::StringToString | Native::StringValueOf => {
                if a.this.string().is_some() {
                    return Ok(a.this);
                }
                if let Some(o) = a.this.object() {
                    if let Class::Primitive(p) = self.heap.class(o)? {
                        if p.string().is_some() {
                            return Ok(*p);
                        }
                    }
                }
                Err(self.type_error("String.prototype method called on an incompatible receiver"))
            }
            Native::SymbolDescription => {
                let s = self.this_symbol(a.this)?;
                Ok(self
                    .heap
                    .symbol_description(s)?
                    .map_or(Value::UNDEFINED, Value::from))
            }
            _ => Err(fault()),
        }
    }

    /// thisBooleanValue (§20.3.3.3.1).
    fn this_boolean(&mut self, v: Value) -> X<bool> {
        if let Some(b) = v.as_bool() {
            return Ok(b);
        }
        if let Some(o) = v.object() {
            if let Class::Primitive(p) = self.heap.class(o)? {
                if let Some(b) = p.as_bool() {
                    return Ok(b);
                }
            }
        }
        Err(self.type_error("Boolean.prototype method called on an incompatible receiver"))
    }

    /// thisNumberValue (§21.1.3.7.1).
    pub(super) fn this_number(&mut self, v: Value) -> X<f64> {
        if let Some(x) = v.as_number() {
            return Ok(x);
        }
        if let Some(o) = v.object() {
            if let Class::Primitive(p) = self.heap.class(o)? {
                if let Some(x) = p.as_number() {
                    return Ok(x);
                }
            }
        }
        Err(self.type_error("Number.prototype method called on an incompatible receiver"))
    }

    /// thisSymbolValue (§20.4.3.4.1).
    fn this_symbol(&mut self, v: Value) -> X<SymRef> {
        if let Some(s) = v.symbol() {
            return Ok(s);
        }
        if let Some(o) = v.object() {
            if let Class::Primitive(p) = self.heap.class(o)? {
                if let Some(s) = p.symbol() {
                    return Ok(s);
                }
            }
        }
        Err(self.type_error("Symbol.prototype method called on an incompatible receiver"))
    }

    /// SymbolDescriptiveString (§20.4.3.3.1): `Symbol(description)`.
    pub(crate) fn symbol_descriptive(&mut self, s: SymRef) -> X<crate::value::StrRef> {
        let description = match self.heap.symbol_description(s)? {
            Some(d) => d,
            None => self.intr_atom(I::Empty)?,
        };
        self.rooted(|e| {
            let head = e.heap.intern_str("Symbol(")?;
            e.tpush(head.into())?;
            let tail = e.heap.intern_str(")")?;
            e.tpush(tail.into())?;
            let t = e.concat(head, description)?;
            e.tpush(t.into())?;
            e.concat(t, tail)
        })
    }

    /// `Symbol.for` (§20.4.2.2).
    fn symbol_for(&mut self, host: &mut dyn Host, key: Value) -> X<Value> {
        let s = self.string_of(host, key)?;
        self.rooted(|e| {
            e.tpush(s.into())?;
            let atom = e.heap.intern(s)?;
            e.tpush(atom.into())?;
            let registry = e.intr_obj(I::SymbolRegistry)?;
            if let Some((v, _)) = e.heap.get_own(registry, PropertyKey::String(atom))? {
                return Ok(v);
            }
            let sym = e.heap.alloc_symbol(Some(atom))?;
            let fixed = Attrs::new(0);
            e.heap
                .define_own(registry, PropertyKey::String(atom), sym.into(), fixed)?;
            let keys = e.intr_obj(I::SymbolKeys)?;
            e.heap
                .define_own(keys, PropertyKey::Symbol(sym), atom.into(), fixed)?;
            Ok(sym.into())
        })
    }
}
