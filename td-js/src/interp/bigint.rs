//! BigInt (§6.1.6.2, §7, §21.2). Own all scratch in the script budget.
//! Operands are rooted when acquiring storage, then read in place.
mod convert;
mod math;
use super::{
    fault,
    natives::{Args, Native as N},
    ops::Hint,
    Abrupt, Engine, ErrorKind, Host, Piece, X,
};
use crate::{
    bytecode::Op,
    heap::{
        bigint::{Big, MAX_BITS, SIGN},
        object::Class,
        Termination,
    },
    Value,
};
use core::cmp::Ordering;
use td_alloc::BudgetVec;

type Digits = BudgetVec<u16>;
const MAX_WORDS: usize = MAX_BITS / 16;

struct Work<'a> {
    host: &'a mut dyn Host,
    fuel: &'a mut i64,
    countdown: &'a mut u32,
}
impl Work<'_> {
    fn compare_mag(&mut self, a: &[u16], b: &[u16]) -> X<Ordering> {
        if a.len() != b.len() {
            return Ok(a.len().cmp(&b.len()));
        }
        for (x, y) in a.iter().rev().zip(b.iter().rev()) {
            self.step()?;
            if x != y {
                return Ok(x.cmp(y));
            }
        }
        Ok(Ordering::Equal)
    }
    fn compare(&mut self, a: Big<'_>, b: Big<'_>) -> X<Ordering> {
        if a.neg != b.neg {
            return Ok(b.neg.cmp(&a.neg));
        }
        let order = self.compare_mag(a.mag, b.mag)?;
        Ok(if a.neg { order.reverse() } else { order })
    }
    fn step(&mut self) -> X<()> {
        Engine::charge_work(self.host, self.fuel, self.countdown, 1)
    }
}

fn push(d: &mut Digits, x: u16) -> X<()> {
    Ok(d.try_push(x).map_err(Termination::from)?)
}
fn trim(d: &mut Digits) {
    while d.last() == Some(&0) {
        d.pop();
    }
}

impl Engine {
    fn big_range(&mut self) -> Abrupt {
        self.throw(ErrorKind::Range, &[Piece::S("BigInt out of range")])
    }
    fn digits(&mut self, n: usize) -> X<Digits> {
        self.heap.safepoint()?;
        Ok(self
            .heap
            .retry(|h| Ok(Digits::with_capacity(h.budget(), n + 1)?))?)
    }
    fn finish_big(&mut self, mut d: Digits, neg: bool) -> X<Value> {
        trim(&mut d);
        if d.len() > MAX_WORDS {
            return Err(self.big_range());
        }
        let sign = SIGN + u16::from(neg && !d.is_empty());
        push(&mut d, sign)?;
        Ok(Value::from_bigint(self.heap.intern_units(&d)?))
    }
    // BufferElement uses just the low 64 bits of the two's complement.
    pub(super) fn big_bits(&self, v: Value) -> X<u64> {
        let x = self.heap.big(v)?;
        let bits = x
            .mag
            .iter()
            .take(4)
            .rev()
            .fold(0u64, |a, &b| (a << 16) | u64::from(b));
        Ok(if x.neg { bits.wrapping_neg() } else { bits })
    }
    pub(super) fn big_from_bits(&mut self, bits: u64, signed: bool) -> X<Value> {
        let neg = signed && (bits as i64) < 0;
        let mut m = if neg { bits.wrapping_neg() } else { bits };
        // Fixed scratch avoids a second allocation on each indexed read.
        let mut units = [0u16; 5];
        let mut len = 0;
        while m != 0 {
            *units.get_mut(len).ok_or_else(fault)? = m as u16;
            len += 1;
            m >>= 16;
        }
        *units.get_mut(len).ok_or_else(fault)? = SIGN + u16::from(neg);
        let atom = self
            .heap
            .intern_units(units.get(..=len).ok_or_else(fault)?)?;
        Ok(Value::from_bigint(atom))
    }
    fn big_constant(&mut self, n: i32) -> X<Value> {
        self.big_from_bits(n as u64, true)
    }
    pub(super) fn big_of(&mut self, h: &mut dyn Host, v: Value, number: bool) -> X<Value> {
        let v = self.primitive_of(h, v, Hint::Number)?;
        if v.bigint().is_some() {
            return Ok(v);
        }
        if let Some(b) = v.as_bool() {
            return self.big_constant(i32::from(b));
        }
        if v.string().is_some() {
            return self
                .read_big(h, v)?
                .ok_or_else(|| self.throw(ErrorKind::Syntax, &[Piece::S("Invalid BigInt")]));
        }
        if number {
            if let Some(n) = v.as_number() {
                return self.big_from_number(n);
            }
        }
        Err(self.type_error("Cannot convert value to BigInt"))
    }
    pub(super) fn compare_big(
        &mut self,
        h: &mut dyn Host,
        x: Value,
        y: Value,
    ) -> X<Option<Ordering>> {
        let (a, b) = if x.bigint().is_some() { (x, y) } else { (y, x) };
        let b = if b.string().is_some() {
            let Some(n) = self.read_big(h, b)? else {
                return Ok(None);
            };
            n
        } else {
            self.numeric_of(h, b)?
        };
        let mut w = Work {
            host: h,
            fuel: &mut self.fuel,
            countdown: &mut self.countdown,
        };
        let order = if let Some(n) = b.as_number() {
            if n.is_nan() {
                return Ok(None);
            }
            convert::compare_number(&mut w, self.heap.big(a)?, n)?
        } else {
            w.compare(self.heap.big(a)?, self.heap.big(b)?)?
        };
        Ok(Some(if x.bigint().is_some() {
            order
        } else {
            order.reverse()
        }))
    }

    pub(super) fn big_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let v = self.arg(a, 0)?;
        match n {
            N::BigIntCtor if !a.new_target.is_undefined() => {
                Err(self.type_error("BigInt cannot be called with new"))
            }
            N::BigIntCtor => self.big_of(h, v, true),
            N::BigAsInt | N::BigAsUint => self.rooted(|e| {
                let bits = e.integer_of(h, v)?;
                if !(0.0..=9007199254740991.0).contains(&bits) {
                    return Err(e.big_range());
                }
                let x = e.big_of(h, e.arg(a, 1)?, false)?;
                e.tpush(x)?;
                e.big_width(h, x, bits as usize, n == N::BigAsInt)
            }),
            _ => {
                let mut x = a.this;
                if let Some(o) = x.object() {
                    if let Class::Primitive(p) = self.heap.class(o)? {
                        x = *p;
                    }
                }
                if x.bigint().is_none() {
                    return Err(self.type_error("Expected a BigInt"));
                }
                if n == N::BigValueOf {
                    return Ok(x);
                }
                let r = if n == N::BigLocale || v.is_undefined() {
                    10.0
                } else {
                    self.integer_of(h, v)?
                };
                if !(2.0..=36.0).contains(&r) {
                    return Err(self.big_range());
                }
                Ok(self.big_string(h, x, r as u32, n == N::BigLocale)?.into())
            }
        }
    }
}
