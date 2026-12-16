//! The abstract operations of ECMA-262 §7.1 and §7.2 the operators need,
//! and the operators of §13.5 to §13.12 and §13.15.3 over them: type
//! conversion with ToPrimitive's calls into script, abstract and strict
//! equality, the relational comparison, string concatenation into ropes,
//! and the numeric operators with IEEE 754 semantics.
//!
//! A value a conversion makes and keeps across a call into script or an
//! allocation is rooted on the register stack past the frames
//! (`Engine::tpush`) until the operator is done.

use super::numconv::{number_to_text, string_to_number, to_int32, to_uint32, NUMBER_TEXT};
use super::props::Key;
use super::{fault, Engine, ErrorKind, Host, Piece, I, X};
use crate::bytecode::Op;
use crate::heap::object::Class;
use crate::heap::{StrView, MAX_STRING};
use crate::value::{StrRef, Value, ValueKind};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hint {
    Default,
    Number,
    String,
}

impl Engine {
    /// ToBoolean (§7.1.2).
    pub(crate) fn truthy(&self, v: Value) -> X<bool> {
        Ok(match v.kind() {
            ValueKind::Undefined | ValueKind::Null => false,
            ValueKind::BigInt => !self.heap.big(v)?.mag.is_empty(),
            ValueKind::Boolean => v == Value::TRUE,
            ValueKind::Number => {
                let n = v.as_number().ok_or_else(fault)?;
                !(n == 0.0 || n.is_nan())
            }
            ValueKind::String => self.heap.string_len(v.string().ok_or_else(fault)?)? > 0,
            ValueKind::Symbol | ValueKind::Object => true,
        })
    }

    /// ToPrimitive (§7.1.1): `@@toPrimitive` with the hint's name, else
    /// OrdinaryToPrimitive, `valueOf` and `toString` in the hint's order.
    pub(crate) fn primitive_of(&mut self, host: &mut dyn Host, v: Value, hint: Hint) -> X<Value> {
        if v.object().is_none() {
            return Ok(v);
        }
        let key = self.sym_key(I::SymToPrimitive)?;
        if let Some(f) = self.get_method(host, v, key)? {
            let name = self.intr(match hint {
                Hint::Default => I::Default,
                Hint::Number => I::Number,
                Hint::String => I::String,
            })?;
            let r = self.call(host, f, v, &[name])?;
            if r.object().is_some() {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[Piece::S("Cannot convert object to primitive value")],
                ));
            }
            return Ok(r);
        }
        self.ordinary_primitive(host, v, hint)
    }

    /// OrdinaryToPrimitive (§7.1.1.1), also used by Date's @@toPrimitive.
    pub(crate) fn ordinary_primitive(
        &mut self,
        host: &mut dyn Host,
        v: Value,
        hint: Hint,
    ) -> X<Value> {
        let order = if hint == Hint::String {
            [I::ToString, I::ValueOf]
        } else {
            [I::ValueOf, I::ToString]
        };
        for name in order {
            let key = self.intr_key(name)?;
            let f = self.get(host, v, key)?;
            if self.callable(f)? {
                let r = self.call(host, f, v, &[])?;
                if r.object().is_none() {
                    return Ok(r);
                }
            }
        }
        Err(self.throw(
            ErrorKind::Type,
            &[Piece::S("Cannot convert object to primitive value")],
        ))
    }

    /// ToNumeric (§7.1.3).
    pub(crate) fn numeric_of(&mut self, h: &mut dyn Host, v: Value) -> X<Value> {
        if v.is_number() {
            return Ok(v);
        }
        let p = self.primitive_of(h, v, Hint::Number)?;
        if p.bigint().is_some() {
            Ok(p)
        } else {
            Ok(Value::number(self.number_of(h, p)?))
        }
    }

    /// ToNumber (§7.1.4).
    pub(crate) fn number_of(&mut self, host: &mut dyn Host, v: Value) -> X<f64> {
        if let Some(n) = v.as_number() {
            return Ok(n);
        }
        let v = self.primitive_of(host, v, Hint::Number)?;
        Ok(match v.kind() {
            ValueKind::BigInt => return Err(self.type_error("Cannot convert a BigInt to a number")),
            ValueKind::Undefined => f64::NAN,
            ValueKind::Null => 0.0,
            ValueKind::Boolean => {
                if v == Value::TRUE {
                    1.0
                } else {
                    0.0
                }
            }
            ValueKind::Number => v.as_number().ok_or_else(fault)?,
            ValueKind::String => {
                let s = v.string().ok_or_else(fault)?;
                let mark = self.tpush(v)?;
                let flat = self.heap.flatten(s);
                self.trunc(mark);
                flat?;
                string_to_number(self.heap.string(s)?)
            }
            ValueKind::Symbol => {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[Piece::S("Cannot convert a Symbol value to a number")],
                ))
            }
            ValueKind::Object => return Err(fault()),
        })
    }

    /// The string of a number (§6.1.6.1.20), a new string.
    pub(crate) fn number_string(&mut self, x: f64) -> X<StrRef> {
        let mut text = [0u8; NUMBER_TEXT];
        let n = number_to_text(x, &mut text);
        let bytes = text.get(..n).ok_or_else(fault)?;
        Ok(self.heap.alloc_string(StrView::Latin1(bytes))?)
    }

    /// The atom of a number's string: a numeric property key.
    pub(crate) fn number_atom(&mut self, x: f64) -> X<StrRef> {
        let mut text = [0u8; NUMBER_TEXT];
        let n = number_to_text(x, &mut text);
        let bytes = text.get(..n).ok_or_else(fault)?;
        if let Some(a) = self.heap.lookup_atom(StrView::Latin1(bytes)) {
            return Ok(a);
        }
        let s = self.heap.alloc_string(StrView::Latin1(bytes))?;
        Ok(self.heap.intern(s)?)
    }

    /// ToString (§7.1.17).
    pub(crate) fn string_of(&mut self, host: &mut dyn Host, v: Value) -> X<StrRef> {
        let v = self.primitive_of(host, v, Hint::String)?;
        Ok(match v.kind() {
            ValueKind::BigInt => self.big_string(host, v, 10, false)?,
            ValueKind::String => v.string().ok_or_else(fault)?,
            ValueKind::Number => self.number_string(v.as_number().ok_or_else(fault)?)?,
            ValueKind::Undefined => self.intr_atom(I::Undefined)?,
            ValueKind::Null => self.intr_atom(I::Null)?,
            ValueKind::Boolean => {
                self.intr_atom(if v == Value::TRUE { I::True } else { I::False })?
            }
            ValueKind::Symbol => {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[Piece::S("Cannot convert a Symbol value to a string")],
                ))
            }
            ValueKind::Object => return Err(fault()),
        })
    }

    /// Whether two strings hold the same units. Each must be rooted.
    pub(crate) fn str_eq(&mut self, a: StrRef, b: StrRef) -> X<bool> {
        if a == b {
            return Ok(true);
        }
        if self.heap.string_len(a)? != self.heap.string_len(b)? {
            return Ok(false);
        }
        if self.heap.is_atom(a)? && self.heap.is_atom(b)? {
            return Ok(false);
        }
        self.heap.flatten(a)?;
        self.heap.flatten(b)?;
        Ok(self.heap.string(a)?.same(self.heap.string(b)?))
    }

    /// Code-unit order of two strings (§7.2.13 step 3). Each must be
    /// rooted.
    pub(crate) fn str_less(&mut self, a: StrRef, b: StrRef) -> X<bool> {
        self.heap.flatten(a)?;
        self.heap.flatten(b)?;
        Ok(self
            .heap
            .string(a)?
            .units()
            .lt(self.heap.string(b)?.units()))
    }

    /// IsStrictlyEqual (§7.2.16). Each must be rooted.
    pub(crate) fn strict_equals(&mut self, a: Value, b: Value) -> X<bool> {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return Ok(x == y);
        }
        if let (Some(x), Some(y)) = (a.string(), b.string()) {
            return self.str_eq(x, y);
        }
        Ok(a == b)
    }

    /// IsLooselyEqual (§7.2.15), iterated rather than recursing. Each
    /// must be rooted.
    fn loose_equals(&mut self, host: &mut dyn Host, a: Value, b: Value) -> X<bool> {
        let mark = self.heap.registers_len();
        let r = self.loose_inner(host, a, b);
        self.trunc(mark);
        r
    }

    fn loose_inner(&mut self, host: &mut dyn Host, mut x: Value, mut y: Value) -> X<bool> {
        for _ in 0..4 {
            let (kx, ky) = (x.kind(), y.kind());
            if kx == ky {
                return self.strict_equals(x, y);
            }
            let nullish = |k| matches!(k, ValueKind::Undefined | ValueKind::Null);
            if nullish(kx) && nullish(ky) {
                return Ok(true);
            }
            match (kx, ky) {
                (ValueKind::BigInt, ValueKind::Number | ValueKind::String)
                | (ValueKind::Number | ValueKind::String, ValueKind::BigInt) => {
                    return Ok(self.compare_big(host, x, y)?.is_some_and(|o| o.is_eq()))
                }
                (ValueKind::Number, ValueKind::String) => {
                    let n = self.number_of(host, y)?;
                    return Ok(x.as_number() == Some(n));
                }
                (ValueKind::String, ValueKind::Number) => {
                    let n = self.number_of(host, x)?;
                    return Ok(y.as_number() == Some(n));
                }
                (ValueKind::Boolean, _) => x = Value::int(i32::from(x == Value::TRUE)),
                (_, ValueKind::Boolean) => y = Value::int(i32::from(y == Value::TRUE)),
                (
                    ValueKind::Object,
                    ValueKind::BigInt | ValueKind::Number | ValueKind::String | ValueKind::Symbol,
                ) => {
                    x = self.primitive_of(host, x, Hint::Default)?;
                    self.tpush(x)?;
                }
                (
                    ValueKind::BigInt | ValueKind::Number | ValueKind::String | ValueKind::Symbol,
                    ValueKind::Object,
                ) => {
                    y = self.primitive_of(host, y, Hint::Default)?;
                    self.tpush(y)?;
                }
                _ => return Ok(false),
            }
        }
        Err(fault())
    }

    /// IsLessThan (§7.2.13): `None` for undefined, a NaN met.
    fn less_than(
        &mut self,
        host: &mut dyn Host,
        a: Value,
        b: Value,
        left_first: bool,
    ) -> X<Option<bool>> {
        let mark = self.heap.registers_len();
        let r = (|| -> X<Option<bool>> {
            let (pa, pb) = if left_first {
                let pa = self.primitive_of(host, a, Hint::Number)?;
                self.tpush(pa)?;
                let pb = self.primitive_of(host, b, Hint::Number)?;
                self.tpush(pb)?;
                (pa, pb)
            } else {
                let pb = self.primitive_of(host, b, Hint::Number)?;
                self.tpush(pb)?;
                let pa = self.primitive_of(host, a, Hint::Number)?;
                self.tpush(pa)?;
                (pa, pb)
            };
            if let (Some(x), Some(y)) = (pa.string(), pb.string()) {
                return Ok(Some(self.str_less(x, y)?));
            }
            if pa.bigint().is_some() || pb.bigint().is_some() {
                return Ok(self.compare_big(host, pa, pb)?.map(|ord| ord.is_lt()));
            }
            let x = self.number_of(host, pa)?;
            let y = self.number_of(host, pb)?;
            if x.is_nan() || y.is_nan() {
                return Ok(None);
            }
            Ok(Some(x < y))
        })();
        self.trunc(mark);
        r
    }

    /// The `typeof` operator (§13.5.3).
    pub(crate) fn type_of(&self, v: Value) -> X<Value> {
        let i = match v.kind() {
            ValueKind::Undefined => I::Undefined,
            ValueKind::Null => I::Object,
            ValueKind::Boolean => I::Boolean,
            ValueKind::Number => I::Number,
            ValueKind::BigInt => I::BigInt,
            ValueKind::String => I::String,
            ValueKind::Symbol => I::Symbol,
            ValueKind::Object => {
                if self.callable(v)? {
                    I::Function
                } else {
                    I::Object
                }
            }
        };
        self.intr(i)
    }

    /// The string concatenation of §13.15.3 step 4, past `MAX_STRING` the
    /// language's RangeError. Each must be rooted.
    pub(crate) fn concat(&mut self, a: StrRef, b: StrRef) -> X<StrRef> {
        let len = self
            .heap
            .string_len(a)?
            .saturating_add(self.heap.string_len(b)?);
        if len > MAX_STRING {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid string length")]));
        }
        Ok(self.heap.concat(a, b)?)
    }

    pub(crate) fn unary(&mut self, host: &mut dyn Host, op: Op, v: Value) -> X<Value> {
        let v = if matches!(op, Op::Neg | Op::Inc | Op::Dec | Op::BitNot | Op::ToNumeric) {
            let x = self.numeric_of(host, v)?;
            if op == Op::ToNumeric {
                return Ok(x);
            }
            if x.bigint().is_some() {
                return self.big_unary(host, op, x);
            }
            x
        } else {
            v
        };
        Ok(match op {
            Op::BigLiteral => self.big_of(host, v, false)?,
            Op::Neg => Value::number(-self.number_of(host, v)?),
            Op::Pos => Value::number(self.number_of(host, v)?),
            Op::BitNot => Value::int(!to_int32(self.number_of(host, v)?)),
            Op::Not => Value::bool(!self.truthy(v)?),
            Op::Typeof => self.type_of(v)?,
            Op::Inc | Op::Dec => {
                if let Some(i) = v.as_int() {
                    let r = if op == Op::Inc {
                        i.checked_add(1)
                    } else {
                        i.checked_sub(1)
                    };
                    if let Some(r) = r {
                        return Ok(Value::int(r));
                    }
                }
                let n = self.number_of(host, v)?;
                Value::number(if op == Op::Inc { n + 1.0 } else { n - 1.0 })
            }
            Op::ToStr => self.string_of(host, v)?.into(),
            Op::ToKey => match self.key_of(host, v, true)? {
                Key::Index(i) => Value::number(f64::from(i)),
                Key::Prop(k) => k.value(),
                Key::Missing(_) => return Err(fault()),
            },
            _ => return Err(fault()),
        })
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn binary(&mut self, host: &mut dyn Host, op: Op, l: Value, r: Value) -> X<Value> {
        // Small integers first: the common case, and exact.
        if let (Some(x), Some(y)) = (l.as_int(), r.as_int()) {
            let fast = match op {
                Op::Add => x.checked_add(y).map(Value::int),
                Op::Sub => x.checked_sub(y).map(Value::int),
                Op::Lt => Some(Value::bool(x < y)),
                Op::Gt => Some(Value::bool(x > y)),
                Op::Le => Some(Value::bool(x <= y)),
                Op::Ge => Some(Value::bool(x >= y)),
                Op::StrictEq | Op::Eq => Some(Value::bool(x == y)),
                Op::StrictNe | Op::Ne => Some(Value::bool(x != y)),
                Op::BitAnd => Some(Value::int(x & y)),
                Op::BitOr => Some(Value::int(x | y)),
                Op::BitXor => Some(Value::int(x ^ y)),
                _ => None,
            };
            if let Some(v) = fast {
                return Ok(v);
            }
        }
        Ok(match op {
            Op::Add => return self.add(host, l, r),
            Op::Sub
            | Op::Mul
            | Op::Div
            | Op::Rem
            | Op::Exp
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor => return self.numeric_binary(host, op, l, r),
            Op::StrictEq => Value::bool(self.strict_equals(l, r)?),
            Op::StrictNe => Value::bool(!self.strict_equals(l, r)?),
            Op::Eq => Value::bool(self.loose_equals(host, l, r)?),
            Op::Ne => Value::bool(!self.loose_equals(host, l, r)?),
            Op::Lt => Value::bool(self.less_than(host, l, r, true)? == Some(true)),
            Op::Gt => Value::bool(self.less_than(host, r, l, false)? == Some(true)),
            Op::Le => Value::bool(self.less_than(host, r, l, false)? == Some(false)),
            Op::Ge => Value::bool(self.less_than(host, l, r, true)? == Some(false)),
            Op::Instanceof => Value::bool(self.instance_of(host, l, r)?),
            Op::In => {
                let Some(o) = r.object() else {
                    return Err(self.throw(
                        ErrorKind::Type,
                        &[
                            Piece::S("Cannot use 'in' operator to search for '"),
                            Piece::V(l),
                            Piece::S("' in "),
                            Piece::V(r),
                        ],
                    ));
                };
                let key = self.key_of(host, l, false)?;
                Value::bool(self.has(host, o, key)?)
            }
            _ => return Err(fault()),
        })
    }

    fn numeric_binary(&mut self, h: &mut dyn Host, op: Op, l: Value, r: Value) -> X<Value> {
        if let (Some(x), Some(y)) = (l.as_number(), r.as_number()) {
            return Self::number_binary(op, x, y);
        }
        self.rooted(|e| {
            let a = e.numeric_of(h, l)?;
            e.tpush(a)?;
            let b = e.numeric_of(h, r)?;
            if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
                Self::number_binary(op, x, y)
            } else {
                e.tpush(b)?;
                e.big_binary(h, op, a, b)
            }
        })
    }

    fn number_binary(op: Op, x: f64, y: f64) -> X<Value> {
        Ok(match op {
            Op::Add => Value::number(x + y),
            Op::Sub => Value::number(x - y),
            Op::Mul => Value::number(x * y),
            Op::Div => Value::number(x / y),
            Op::Rem => Value::number(x % y),
            Op::Exp => Value::number(exponentiate(x, y)),
            Op::Shl => Value::int(to_int32(x).wrapping_shl(to_uint32(y) & 31)),
            Op::Shr => Value::int(to_int32(x) >> (to_uint32(y) & 31)),
            Op::UShr => Value::number(f64::from(to_uint32(x) >> (to_uint32(y) & 31))),
            Op::BitAnd => Value::int(to_int32(x) & to_int32(y)),
            Op::BitOr => Value::int(to_int32(x) | to_int32(y)),
            Op::BitXor => Value::int(to_int32(x) ^ to_int32(y)),
            _ => return Err(fault()),
        })
    }

    /// The addition operator (§13.15.3): a concatenation if either
    /// primitive is a string, else a sum.
    fn add(&mut self, host: &mut dyn Host, l: Value, r: Value) -> X<Value> {
        if let (Some(x), Some(y)) = (l.as_number(), r.as_number()) {
            return Ok(Value::number(x + y));
        }
        if let (Some(a), Some(b)) = (l.string(), r.string()) {
            return Ok(self.concat(a, b)?.into());
        }
        let mark = self.heap.registers_len();
        let result = (|| -> X<Value> {
            let lp = self.primitive_of(host, l, Hint::Default)?;
            let lat = self.tpush(lp)?;
            let rp = self.primitive_of(host, r, Hint::Default)?;
            let rat = self.tpush(rp)?;
            if lp.string().is_some() || rp.string().is_some() {
                let ls = self.string_of(host, lp)?;
                self.set_abs(lat, ls.into())?;
                let rs = self.string_of(host, rp)?;
                self.set_abs(rat, rs.into())?;
                return Ok(self.concat(ls, rs)?.into());
            }
            self.numeric_binary(host, Op::Add, lp, rp)
        })();
        self.trunc(mark);
        result
    }

    pub(crate) fn is_array(&mut self, host: &mut dyn Host, v: Value) -> X<bool> {
        let Some(mut o) = v.object() else {
            return Ok(false);
        };
        loop {
            match self.heap.class(o)? {
                Class::Proxy {
                    target: Some(t), ..
                } => o = *t,
                Class::Proxy { .. } => return Err(self.type_error("Revoked proxy")),
                Class::Array { .. } => return Ok(true),
                _ => return Ok(false),
            }
            self.charge(host, 1)?;
        }
    }
}

/// Number::exponentiate (§6.1.6.1.3): IEEE 754's `pow` but where the
/// language departs from it, a NaN exponent and ±1 to an infinity.
pub(super) fn exponentiate(base: f64, exponent: f64) -> f64 {
    if exponent.is_nan() {
        return f64::NAN;
    }
    if exponent == 0.0 {
        return 1.0;
    }
    if base.is_nan() {
        return f64::NAN;
    }
    if exponent.is_infinite() && (base == 1.0 || base == -1.0) {
        return f64::NAN;
    }
    td_math::f64::pow(base, exponent)
}
