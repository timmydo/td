//! Little-endian base 2¹⁶ arithmetic. Signed operations stream
//! two's complement with one extra sign word.
use super::*;

fn negate(word: u16, carry: &mut bool) -> u16 {
    let (d, c) = (!word).overflowing_add(u16::from(*carry));
    *carry = c;
    d
}

fn twos(b: Big<'_>) -> impl Iterator<Item = u16> + '_ {
    let mut carry = true;
    (0..).map(move |i| {
        if b.neg {
            negate(b.word(i), &mut carry)
        } else {
            b.word(i)
        }
    })
}

fn uncomplement(w: &mut Work<'_>, d: &mut Digits) -> X<()> {
    let mut c = true;
    for x in d.iter_mut() {
        w.step()?;
        *x = negate(*x, &mut c);
    }
    Ok(())
}

fn zeros(w: &mut Work<'_>, d: &mut Digits, count: usize) -> X<()> {
    for _ in 0..count {
        w.step()?;
        push(d, 0)?;
    }
    Ok(())
}

fn multiply(w: &mut Work<'_>, d: &mut Digits, a: Big<'_>, b: Big<'_>) -> X<()> {
    zeros(w, d, a.mag.len() + b.mag.len())?;
    for (i, &x) in a.mag.iter().enumerate() {
        w.step()?;
        if x == 0 {
            continue;
        }
        let mut carry = 0;
        let row = d.get_mut(i..).ok_or_else(fault)?;
        for (slot, &y) in row.iter_mut().zip(b.mag) {
            w.step()?;
            let z = carry + u32::from(*slot) + u32::from(x) * u32::from(y);
            *slot = z as u16;
            carry = z >> 16;
        }
        *row.get_mut(b.mag.len()).ok_or_else(fault)? = carry as u16;
    }
    Ok(())
}

fn divide(w: &mut Work<'_>, q: &mut Digits, r: &mut Digits, a: Big<'_>, b: Big<'_>) -> X<()> {
    zeros(w, q, a.mag.len())?;
    // The top m-1 words are already smaller than an m-word divisor.
    // Seed the remainder directly instead of shifting them in bitwise.
    let head = a.mag.len() + 1 - b.mag.len();
    for &x in a.mag.get(head..).ok_or_else(fault)? {
        w.step()?;
        push(r, x)?;
    }
    for bit in (0..a.bits().min(head * 16)).rev() {
        w.step()?;
        let mut carry = u16::from(a.bit(bit));
        for word in r.iter_mut() {
            w.step()?;
            let next = *word >> 15;
            *word = (*word << 1) | carry;
            carry = next;
        }
        if carry != 0 {
            push(r, carry)?;
        }
        if !w.compare_mag(r, b.mag)?.is_lt() {
            let mut borrow = 0;
            for (i, word) in r.iter_mut().enumerate() {
                w.step()?;
                let z = i32::from(*word) - i32::from(b.word(i)) - borrow;
                *word = z as u16;
                borrow = i32::from(z < 0);
            }
            trim(r);
            *q.get_mut(bit / 16).ok_or_else(fault)? |= 1 << (bit % 16);
        }
    }
    Ok(())
}

fn bounded(b: Big<'_>) -> usize {
    if b.mag.len() > 2 {
        return MAX_BITS + 1;
    }
    usize::from(b.word(0)) | (usize::from(b.word(1)) << 16)
}

impl Engine {
    pub(super) fn big_width(
        &mut self,
        h: &mut dyn Host,
        x: Value,
        bits: usize,
        signed: bool,
    ) -> X<Value> {
        let b = self.heap.big(x)?;
        if bits > b.bits() && (signed || !b.neg) {
            return Ok(x);
        }
        if bits > MAX_BITS {
            return Err(self.big_range());
        }
        if bits == 0 {
            return self.big_constant(0);
        }
        let n = bits.div_ceil(16);
        let mut d = self.digits(n)?;
        let mut w = Work {
            host: h,
            fuel: &mut self.fuel,
            countdown: &mut self.countdown,
        };
        for word in twos(self.heap.big(x)?).take(n) {
            w.step()?;
            push(&mut d, word)?;
        }
        let top = d.last_mut().ok_or_else(fault)?;
        let neg = signed && *top & (1 << ((bits - 1) % 16)) != 0;
        let mask = u16::MAX >> (n * 16 - bits);
        if neg {
            *top |= !mask;
            uncomplement(&mut w, &mut d)?;
        } else {
            *top &= mask;
        }
        self.finish_big(d, neg)
    }

    pub(in crate::interp) fn big_unary(&mut self, h: &mut dyn Host, op: Op, x: Value) -> X<Value> {
        self.rooted(|e| {
            e.tpush(x)?;
            let (arg, op) = match op {
                Op::Inc => (1, Op::Add),
                Op::Dec => (1, Op::Sub),
                Op::BitNot => (-1, Op::BitXor),
                Op::Neg => {
                    let zero = e.big_constant(0)?;
                    e.tpush(zero)?;
                    return e.big_binary(h, Op::Sub, zero, x);
                }
                _ => return Err(fault()),
            };
            let y = e.big_constant(arg)?;
            e.tpush(y)?;
            e.big_binary(h, op, x, y)
        })
    }

    pub(in crate::interp) fn big_binary(
        &mut self,
        h: &mut dyn Host,
        op: Op,
        x: Value,
        y: Value,
    ) -> X<Value> {
        if x.bigint().is_none() || y.bigint().is_none() {
            return Err(self.type_error("Cannot mix BigInt and other numeric types"));
        }
        let (a, b) = (self.heap.big(x)?, self.heap.big(y)?);
        match op {
            Op::Mul => return self.big_mul(h, x, y),
            Op::Div | Op::Rem => {
                if b.mag.is_empty() {
                    return Err(self.big_range());
                }
                if a.bits() < b.bits() {
                    return if op == Op::Div {
                        self.big_constant(0)
                    } else {
                        Ok(x)
                    };
                }
                let (qn, rn) = (a.mag.len(), b.mag.len() + 1);
                let mut q = self.digits(qn)?;
                let mut r = self.digits(rn)?;
                let (a, b) = (self.heap.big(x)?, self.heap.big(y)?);
                let mut w = Work {
                    host: h,
                    fuel: &mut self.fuel,
                    countdown: &mut self.countdown,
                };
                divide(&mut w, &mut q, &mut r, a, b)?;
                return if op == Op::Div {
                    self.finish_big(q, a.neg ^ b.neg)
                } else {
                    self.finish_big(r, a.neg)
                };
            }
            Op::Exp => return self.big_pow(h, x, y),
            Op::UShr => return Err(self.type_error("BigInt has no unsigned right shift")),
            Op::Shl | Op::Shr => return self.big_shift(h, x, bounded(b), (op == Op::Shl) ^ b.neg),
            _ => {}
        }
        let n = a.mag.len().max(b.mag.len()) + 1;
        let mut d = self.digits(n)?;
        let mut w = Work {
            host: h,
            fuel: &mut self.fuel,
            countdown: &mut self.countdown,
        };
        let mut carry = u32::from(op == Op::Sub);
        for (u, v) in twos(self.heap.big(x)?).zip(twos(self.heap.big(y)?)).take(n) {
            w.step()?;
            let word = match op {
                Op::BitAnd => u & v,
                Op::BitOr => u | v,
                Op::BitXor => u ^ v,
                Op::Add | Op::Sub => {
                    let z = u32::from(u) + u32::from(if op == Op::Sub { !v } else { v }) + carry;
                    carry = z >> 16;
                    z as u16
                }
                _ => return Err(fault()),
            };
            push(&mut d, word)?;
        }
        let neg = d.last().is_some_and(|&x| x >= 32768);
        if neg {
            uncomplement(&mut w, &mut d)?;
        }
        self.finish_big(d, neg)
    }

    fn big_mul(&mut self, h: &mut dyn Host, x: Value, y: Value) -> X<Value> {
        let (a, b) = (self.heap.big(x)?, self.heap.big(y)?);
        if a.mag.is_empty() {
            return Ok(x);
        }
        if b.mag.is_empty() {
            return Ok(y);
        }
        if a.bits() + b.bits() > MAX_BITS + 1 {
            return Err(self.big_range());
        }
        let mut d = self.digits(a.mag.len() + b.mag.len())?;
        let (a, b) = (self.heap.big(x)?, self.heap.big(y)?);
        let mut w = Work {
            host: h,
            fuel: &mut self.fuel,
            countdown: &mut self.countdown,
        };
        multiply(&mut w, &mut d, a, b)?;
        self.finish_big(d, a.neg ^ b.neg)
    }

    fn big_pow(&mut self, h: &mut dyn Host, mut base: Value, exponent: Value) -> X<Value> {
        let (a, b) = (self.heap.big(base)?, self.heap.big(exponent)?);
        if b.neg {
            return Err(self.big_range());
        }
        if b.mag.is_empty() {
            return self.big_constant(1);
        }
        if a.mag.is_empty() {
            return Ok(base);
        }
        if a.mag == [1] {
            return if b.bit(0) {
                Ok(base)
            } else {
                self.big_constant(1)
            };
        }
        let mut n = bounded(b);
        if n > MAX_BITS || (a.bits() - 1).saturating_mul(n) >= MAX_BITS {
            return Err(self.big_range());
        }
        self.rooted(|e| {
            let mut y = e.big_constant(1)?;
            let result = e.tpush(y)?;
            let power = e.tpush(base)?;
            while n != 0 {
                if n & 1 != 0 {
                    y = e.big_mul(h, y, base)?;
                    e.set_abs(result, y)?;
                }
                n >>= 1;
                if n != 0 {
                    base = e.big_mul(h, base, base)?;
                    e.set_abs(power, base)?;
                }
            }
            Ok(y)
        })
    }

    fn big_shift(&mut self, h: &mut dyn Host, x: Value, count: usize, left: bool) -> X<Value> {
        let a = self.heap.big(x)?;
        if count == 0 || a.mag.is_empty() {
            return Ok(x);
        }
        let size = if left {
            if count > MAX_BITS - a.bits() {
                return Err(self.big_range());
            }
            a.bits() + count
        } else {
            if count >= a.bits() {
                return self.big_constant(-i32::from(a.neg));
            }
            a.bits() - count
        };
        let mut d = self.digits(size.div_ceil(16) + 1)?;
        let a = self.heap.big(x)?;
        let mut w = Work {
            host: h,
            fuel: &mut self.fuel,
            countdown: &mut self.countdown,
        };
        let (whole, shift) = (count / 16, count % 16);
        if left {
            zeros(&mut w, &mut d, whole)?;
            let mut carry = 0;
            for &word in a.mag {
                w.step()?;
                let z = (u32::from(word) << shift) | carry;
                push(&mut d, z as u16)?;
                carry = z >> 16;
            }
            if carry != 0 {
                push(&mut d, carry as u16)?;
            }
        } else {
            // Floor negative values when any discarded bit was set.
            let mut carry = u32::from(a.neg && (a.word(whole) & ((1u16 << shift) - 1)) != 0);
            if a.neg && carry == 0 {
                for &x in a.mag.iter().take(whole) {
                    w.step()?;
                    if x != 0 {
                        carry = 1;
                        break;
                    }
                }
            }
            for i in whole..a.mag.len() {
                w.step()?;
                let pair = u32::from(a.word(i)) | (u32::from(a.word(i + 1)) << 16);
                let z = carry + ((pair >> shift) & 65535);
                push(&mut d, z as u16)?;
                carry = z >> 16;
            }
            if carry != 0 {
                push(&mut d, carry as u16)?;
            }
        }
        self.finish_big(d, a.neg)
    }
}
